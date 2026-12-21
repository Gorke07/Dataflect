//! `native-mysql-backup` and `--native-mysql-restore` (`server_mysql_backup.go`, `server_mysql_restore.go`,
//! `server_mysql_restore_sql.go`).
//!
//! A backup holds the engine's DDL fence on one session while `mysqldump` or `mariadb-dump` writes a logical
//! snapshot of one database, then checks that the inventory did not change and that the dump is within the narrow SQL
//! subset a restore accepts. A restore never runs a SQL client: it validates the archive, creates the tables, replays
//! the rows in one transaction over a pinned TLS session, adds the foreign keys last and checks the result.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    ARCHIVE_LIMIT, BACKUP_MAGIC, COPY_BUFFER, Fail, Limits, Outcome, Restored, Review, Scratch, TIMEOUT, authorize, executable, private_file, write_out,
};
use crate::browse::Object;
use crate::mysql::{self, Conn, Error};
use crate::source::Source;

/// `mysqlBackupMagic`.
const MAGIC: &[u8] = b"CYMYSQL1";
/// `mysqlBackupManifestMax`.
const MANIFEST_MAX: usize = 4096;
/// `mysqlBackupMaxTables`.
const MAX_TABLES: usize = 256;
/// `nativeExportChunkMax`: the largest frame.
const CHUNK_MAX: usize = 64 * 1024;
/// `mysqlRestoreStatementLimit`.
const STATEMENT_LIMIT: usize = 8 << 20;
/// `mysqlRestoreDDLSizeLimit`.
const DDL_SIZE_LIMIT: usize = 16 << 20;
/// `mysqlRestoreTableLimit`.
const TABLE_LIMIT: usize = 1000;
/// `mysqlRestoreRowLimit`.
const ROW_LIMIT: usize = 1_000_000;
/// `mysqlRelationshipDDLByteLimit`.
const DEFINITION_LIMIT: usize = 2 * 1024 * 1024;
/// `mysqlRestoreMode`.
const RESTORE_MODE: &str = "STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO,NO_ENGINE_SUBSTITUTION";

pub(super) const BACKUP: &str = "native-mysql-backup";
pub(super) const RESTORE: &str = "--native-mysql-restore";

type Row = Vec<Option<String>>;

/// How a catalog statement failed.
enum Step {
    /// The limits stopped it.
    Stopped(Fail),
    /// The server or the connection failed it, or it returned no row.
    Failed,
}

impl Step {
    /// `postgresRestoreFailure`: the stop, else `errPostgresRestoreFailed`.
    fn failure(self, limits: &Limits) -> Fail {
        match self {
            Self::Stopped(reason) => reason,
            Self::Failed => limits.or(Fail::Failed),
        }
    }
}

/// The rows of `sql`, at most `limit` of them, and whether there were more.
async fn rows(limits: &Limits, conn: &mut Conn, sql: &str, args: &[&str], limit: usize) -> Result<(Vec<Row>, bool), Step> {
    match limits.guard(mysql::catalog_rows(conn, sql, args, limit)).await {
        Err(reason) => Err(Step::Stopped(reason)),
        Ok(Err(_)) => Err(Step::Failed),
        Ok(Ok(found)) => Ok(found),
    }
}

/// `QueryRowContext`: the first row, or a failure when there is none.
async fn row(limits: &Limits, conn: &mut Conn, sql: &str, args: &[&str]) -> Result<Row, Step> {
    rows(limits, conn, sql, args, 1).await?.0.into_iter().next().ok_or(Step::Failed)
}

/// `Exec` of `sql` as text.
async fn exec(limits: &Limits, conn: &mut Conn, sql: &str) -> Result<Result<(), Error>, Fail> {
    limits.guard(conn.exec(sql)).await
}

/// Scanning a column into a string: NULL fails.
fn text(row: &Row, index: usize) -> Option<String> {
    row.get(index).cloned().flatten()
}

/// Scanning a column into an integer.
fn integer(row: &Row, index: usize) -> Option<i64> {
    text(row, index)?.parse().ok()
}

/// Scanning a column into a Boolean (`strconv.ParseBool`).
fn boolean(row: &Row, index: usize) -> Option<bool> {
    match text(row, index)?.as_str() {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

/// Go's `strings.ToUpper`: each character's single uppercase form, when it has one.
fn go_upper(text: &str) -> String {
    text.chars()
        .map(|char| {
            let mut upper = char.to_uppercase();
            match (upper.next(), upper.next()) {
                (Some(single), None) => single,
                _ => char,
            }
        })
        .collect()
}

/// `quote("mysql", name)`.
fn quote(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// ---------------------------------------------------------------------------------------------------------------
// The dump and restore tools.

/// `mysqlTools`.
pub(super) struct Tools {
    pub(super) dump: PathBuf,
    pub(super) restore: PathBuf,
}

impl Tools {
    /// The version both tools report, or "" when they differ (`selectedRecoveryToolIdentity`).
    pub(super) async fn version(&self, limits: &Limits, flavor: &str) -> String {
        let deadline = limits.deadline;
        let dump = tool_version(limits, &self.dump, flavor, deadline).await;
        if dump == tool_version(limits, &self.restore, flavor, deadline).await { dump } else { String::new() }
    }
}

/// The directories `discoverMySQLBackupTools` tries, in order.
fn tool_directories(flavor: &str) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if cfg!(target_os = "macos") {
        // The newest supported MariaDB line first. Each line's client pair was run against servers of all three
        // lines (the live recovery tests), with the same restore results.
        let formulas: &[&str] = if flavor == "mariadb" { &["mariadb@11.8", "mariadb@11.4", "mariadb@10.11"] } else { &["mysql@8.4"] };
        for base in ["/opt/homebrew", "/usr/local"] {
            let base = Path::new(base);
            directories.extend(formulas.iter().map(|formula| base.join("opt").join(formula).join("bin")));
            directories.push(base.join("opt").join(flavor).join("bin"));
            directories.push(base.join("bin"));
        }
        if flavor == "mysql" {
            directories.push(PathBuf::from("/usr/local/mysql/bin"));
        }
    } else if cfg!(target_os = "linux") {
        directories.extend(["/usr/bin", "/usr/local/mysql/bin", "/usr/local/bin"].map(PathBuf::from));
    }
    #[cfg(windows)]
    directories.extend(if flavor == "mysql" {
        crate::win::program_files(&["MySQL", "MySQL Server 8.4", "bin"])
    } else {
        ["MariaDB 11.8", "MariaDB 11.4", "MariaDB 10.11"].into_iter().flat_map(|install| crate::win::program_files(&[install, "bin"])).collect::<Vec<_>>()
    });
    directories
}

/// The tools' version (`isCompatible`'s `version`): `--no-defaults --version` within the discovery's time.
async fn tool_version(limits: &Limits, path: &Path, flavor: &str, deadline: tokio::time::Instant) -> String {
    let directory = path.parent().unwrap_or(Path::new("/"));
    let mut output = Vec::new();
    let command = super::command(path, &["--no-defaults", "--version"], directory, &[]);
    let ran = tokio::time::timeout_at(deadline, super::run(limits, command, super::Sink::Buffer(&mut output), 4096, || {})).await;
    if !matches!(ran, Ok(Ok(super::Ran { success: true, .. }))) {
        return String::new();
    }
    mysql::backup_version(&String::from_utf8_lossy(&output), flavor)
}

/// `discoverMySQLBackupTools`: the first directory with both tools of the same supported version.
pub(super) async fn find_tools(limits: &Limits, flavor: &str) -> Result<Tools, Fail> {
    let (dump, restore) = match flavor {
        "mysql" => ("mysqldump", "mysql"),
        "mariadb" => ("mariadb-dump", "mariadb"),
        _ => return Err(Fail::MysqlBackupUnsupported),
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    for directory in tool_directories(flavor) {
        let (dump, restore) = (super::tool_path(&directory, dump), super::tool_path(&directory, restore));
        if !executable(&dump) || !executable(&restore) {
            continue;
        }
        let version = tool_version(limits, &dump, flavor, deadline).await;
        if !version.is_empty() && version == tool_version(limits, &restore, flavor, deadline).await {
            return Ok(Tools { dump, restore });
        }
    }
    Err(Fail::ToolsUnavailable)
}

/// `mysqlUtilityOptionValue`.
fn option_value(value: &str) -> Option<String> {
    if value.contains(['\0', '\r', '\n']) {
        return None;
    }
    Some(format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"")))
}

/// `mysqlUtilityOptions`: a private options file that points the tool at `source` with verified TLS.
fn utility_options(source: &Source, flavor: &str, scratch: &Scratch) -> Result<PathBuf, Fail> {
    let ca = source.ca_certificate_pem.as_deref().unwrap_or_default();
    if source.engine != "mysql"
        || !source.direct_tls()
        || source.uses_ssh()
        || ca.is_empty()
        || source.port == 0
        || !crate::data::valid_identifier(&source.database)
        || source.user.is_empty()
        || !scratch.0.is_absolute()
        || crate::policy::normalized_host(&source.host).is_none()
        || mysql::settings(source).is_err()
        || !scratch.private()
    {
        return Err(Fail::MysqlBackupUnsupported);
    }
    let ca_path = scratch.0.join("mysql-ca.pem");
    if !private_file(&ca_path, ca) {
        return Err(Fail::BackupFailed);
    }
    let mut options = String::from("[client]\nprotocol=TCP\ntls-version=TLSv1.2,TLSv1.3\n");
    match flavor {
        "mysql" => options.push_str("ssl-mode=VERIFY_IDENTITY\n"),
        "mariadb" => options.push_str("ssl\nssl-verify-server-cert\n"),
        _ => return Err(Fail::MysqlBackupUnsupported),
    }
    let path_text = |path: &Path| path.to_string_lossy().into_owned();
    let mut fields = vec![
        ("host", source.host.clone()),
        ("port", source.port.to_string()),
        ("user", source.user.clone()),
        ("password", source.password.clone()),
        ("ssl-ca", path_text(&ca_path)),
    ];
    if source.has_client_identity() {
        let (certificate, key) = (scratch.0.join("mysql-cert.pem"), scratch.0.join("mysql-key.pem"));
        if !private_file(&certificate, source.client_certificate_pem.as_deref().unwrap_or_default())
            || !private_file(&key, source.client_private_key_pem.as_deref().unwrap_or_default())
        {
            return Err(Fail::BackupFailed);
        }
        fields.push(("ssl-cert", path_text(&certificate)));
        fields.push(("ssl-key", path_text(&key)));
    }
    for (name, value) in fields {
        let quoted = option_value(&value).ok_or(Fail::MysqlBackupUnsupported)?;
        options.push_str(&format!("{name}={quoted}\n"));
    }
    let path = scratch.0.join("mysql-client.cnf");
    if !private_file(&path, &options) {
        return Err(Fail::BackupFailed);
    }
    Ok(path)
}

// ---------------------------------------------------------------------------------------------------------------
// Backup.

/// `mysqlBackupManifest`.
#[derive(Serialize)]
struct Manifest {
    version: i64,
    flavor: String,
    database: String,
    character_set: String,
    collation: String,
    sql_bytes: i64,
    sha256: String,
}

/// `mysqlBackupFlavor`.
async fn backup_flavor(limits: &Limits, conn: &mut Conn) -> Result<&'static str, Fail> {
    let found = row(limits, conn, "SELECT VERSION(),@@version_comment", &[]).await.map_err(|_| Fail::BackupFailed)?;
    let (Some(version), Some(comment)) = (text(&found, 0), text(&found, 1)) else { return Err(Fail::BackupFailed) };
    mysql::server_flavor(&version, &comment).ok_or(Fail::MysqlBackupUnsupported)
}

/// `mysqlRecoveryCollationExists`.
async fn collation_exists(limits: &Limits, conn: &mut Conn, flavor: &str, charset: &str, collation: &str) -> Result<bool, Step> {
    // A shared MariaDB UCA collation can have a NULL character set in COLLATIONS.
    let (catalog, name) = if flavor == "mariadb" { ("COLLATION_CHARACTER_SET_APPLICABILITY", "FULL_COLLATION_NAME") } else { ("COLLATIONS", "COLLATION_NAME") };
    let statement = format!("SELECT EXISTS (SELECT 1 FROM INFORMATION_SCHEMA.{catalog} WHERE BINARY CHARACTER_SET_NAME=BINARY ? AND BINARY {name}=BINARY ?)");
    let found = row(limits, conn, &statement, &[charset, collation]).await?;
    boolean(&found, 0).ok_or(Step::Failed)
}

/// `mysqlBackupDatabaseDefaults`: a utf8mb4 database with a plain collation the server knows.
async fn database_defaults(limits: &Limits, conn: &mut Conn, flavor: &str) -> Result<(String, String), Fail> {
    let unsupported = Fail::MysqlBackupUnsupported;
    let found = row(
        limits,
        conn,
        "SELECT DEFAULT_CHARACTER_SET_NAME,DEFAULT_COLLATION_NAME
		FROM INFORMATION_SCHEMA.SCHEMATA WHERE BINARY SCHEMA_NAME=BINARY DATABASE()",
        &[],
    )
    .await
    .map_err(|_| unsupported)?;
    let (Some(charset), Some(collation)) = (text(&found, 0), text(&found, 1)) else { return Err(unsupported) };
    if charset != "utf8mb4"
        || !collation.starts_with("utf8mb4_")
        || collation.len() > 64
        || !collation.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(unsupported);
    }
    match collation_exists(limits, conn, flavor, &charset, &collation).await {
        Ok(true) => Ok((charset, collation)),
        _ => Err(unsupported),
    }
}

/// `acquireMySQLBackupFence`: the instance backup lock (MySQL) or the DDL-blocking backup stage (MariaDB), and the
/// statement that releases it.
async fn acquire_fence(limits: &Limits, conn: &mut Conn, flavor: &str) -> Result<&'static str, Fail> {
    let (acquire, unlock): (&[&str], &str) = if flavor == "mysql" {
        (&["LOCK INSTANCE FOR BACKUP"], "UNLOCK INSTANCE")
    } else {
        (&["BACKUP STAGE START", "BACKUP STAGE BLOCK_DDL"], "BACKUP STAGE END")
    };
    // The lock statements have six seconds together.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    if within(limits, conn, "SET SESSION lock_wait_timeout=5", deadline).await.is_err() {
        return Err(Fail::MysqlBackupUnsupported);
    }
    for (index, statement) in acquire.iter().enumerate() {
        if let Err(stopped) = within(limits, conn, statement, deadline).await {
            if index > 0 {
                release_fence(conn, unlock).await;
            }
            return Err(stopped.or(limits.stopped_now()).unwrap_or(Fail::MysqlBackupUnsupported));
        }
    }
    Ok(unlock)
}

/// A fence statement before `deadline`: the stop when the limits ended it.
async fn within(limits: &Limits, conn: &mut Conn, statement: &str, deadline: tokio::time::Instant) -> Result<(), Option<Fail>> {
    match tokio::time::timeout_at(deadline, exec(limits, conn, statement)).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Err(reason)) => Err(Some(reason)),
        _ => Err(None),
    }
}

/// The fence's release, within a second and whatever its result.
async fn release_fence(conn: &mut Conn, unlock: &str) {
    let _ = tokio::time::timeout(Duration::from_secs(1), conn.exec(unlock)).await;
}

/// `mysqlBackupInventory`: each table's definition without its `AUTO_INCREMENT` counter.
type Inventory = HashMap<String, String>;

/// The grantee spelling of `CURRENT_USER()`.
const GRANTEE: &str = "CONCAT(QUOTE(LEFT(CURRENT_USER(),CHAR_LENGTH(CURRENT_USER())-
		CHAR_LENGTH(SUBSTRING_INDEX(CURRENT_USER(),'@',-1))-1)), '@', QUOTE(SUBSTRING_INDEX(CURRENT_USER(),'@',-1)))";

/// `inspectMySQLBackupScope`: an ordinary database of up to 256 InnoDB base tables, no triggers, routines or
/// events, direct schema grants that show the whole inventory, and table definitions a restore can reproduce.
async fn inventory(limits: &Limits, conn: &mut Conn, database: &str) -> Result<Inventory, Fail> {
    let unsupported = Fail::MysqlBackupUnsupported;
    let found = row(limits, conn, "SELECT DATABASE(),@@session.sql_mode", &[]).await.map_err(|_| unsupported)?;
    let (Some(actual), Some(mode)) = (text(&found, 0), text(&found, 1)) else { return Err(unsupported) };
    if actual != database || matches!(database.to_lowercase().as_str(), "mysql" | "sys" | "information_schema" | "performance_schema" | "ndbinfo") {
        return Err(unsupported);
    }
    if mode.split(',').any(|flag| matches!(flag, "ANSI_QUOTES" | "NO_TABLE_OPTIONS" | "NO_FIELD_OPTIONS" | "NO_KEY_OPTIONS" | "ORACLE")) {
        return Err(unsupported);
    }
    // Privilege-filtered metadata alone cannot prove objects absent: direct schema grants show the inventory.
    let statement = format!(
        "SELECT COUNT(DISTINCT PRIVILEGE_TYPE) FROM INFORMATION_SCHEMA.SCHEMA_PRIVILEGES
		WHERE BINARY TABLE_SCHEMA=BINARY DATABASE() AND BINARY GRANTEE=BINARY {GRANTEE}
		AND PRIVILEGE_TYPE IN ('SELECT','TRIGGER','EVENT','EXECUTE')"
    );
    let found = row(limits, conn, &statement, &[]).await.map_err(|_| unsupported)?;
    if integer(&found, 0) != Some(4) {
        return Err(unsupported);
    }
    let found = row(
        limits,
        conn,
        "SELECT EXISTS (
		SELECT 1 FROM INFORMATION_SCHEMA.TRIGGERS WHERE BINARY TRIGGER_SCHEMA=BINARY DATABASE()
	) OR EXISTS (
		SELECT 1 FROM INFORMATION_SCHEMA.ROUTINES WHERE BINARY ROUTINE_SCHEMA=BINARY DATABASE()
	) OR EXISTS (
		SELECT 1 FROM INFORMATION_SCHEMA.EVENTS WHERE BINARY EVENT_SCHEMA=BINARY DATABASE()
	)",
        &[],
    )
    .await
    .map_err(|_| unsupported)?;
    if boolean(&found, 0) != Some(false) {
        return Err(unsupported);
    }
    let statement = format!(
        "SELECT TABLE_NAME,TABLE_TYPE,COALESCE(ENGINE,''),COALESCE(CREATE_OPTIONS,'')
		FROM INFORMATION_SCHEMA.TABLES WHERE {} ORDER BY BINARY TABLE_NAME LIMIT 257",
        crate::mysql_data::CURRENT_SCHEMA
    );
    let (found, _) = rows(limits, conn, &statement, &[], 257).await.map_err(|_| unsupported)?;
    let mut names = Vec::with_capacity(found.len());
    for table in &found {
        let (Some(name), Some(kind), Some(engine), Some(options)) = (text(table, 0), text(table, 1), text(table, 2), text(table, 3)) else {
            return Err(unsupported);
        };
        if kind != "BASE TABLE"
            || engine != "InnoDB"
            || !crate::data::valid_identifier(&name)
            || name.contains(['\r', '\n'])
            || options.to_lowercase().contains("partitioned")
            || names.len() == MAX_TABLES
        {
            return Err(unsupported);
        }
        names.push(name);
    }
    if names.is_empty() {
        return Err(unsupported);
    }
    let tables: HashSet<String> = names.iter().cloned().collect();
    let mut inventory = Inventory::with_capacity(names.len());
    let mut definition_bytes = 0;
    for name in names {
        let definition = inspect_table(limits, conn, database, &name, &mode, &tables).await?;
        definition_bytes += definition.len();
        if definition_bytes > DDL_SIZE_LIMIT {
            return Err(unsupported);
        }
        inventory.insert(name, definition);
    }
    Ok(inventory)
}

/// `inspectMySQLBackupTable`: a definition a restore can reproduce, whose foreign keys stay inside the database.
async fn inspect_table(limits: &Limits, conn: &mut Conn, database: &str, name: &str, mode: &str, tables: &HashSet<String>) -> Result<String, Fail> {
    let unsupported = Fail::MysqlBackupUnsupported;
    let object = Object { schema: database.to_owned(), name: name.to_owned(), kind: "table".into() };
    let statement = format!("SHOW CREATE TABLE {}", crate::mysql_catalog::qualified(&object));
    let found = row(limits, conn, &statement, &[]).await.map_err(|_| unsupported)?;
    let (Some(returned), Some(definition)) = (text(&found, 0), text(&found, 1)) else { return Err(unsupported) };
    if returned != name || definition.len() > DEFINITION_LIMIT {
        return Err(unsupported);
    }
    let escape = !format!(",{mode},").contains(",NO_BACKSLASH_ESCAPES,");
    let Some((clauses, suffix)) = crate::mysql_schema::append_clauses(&definition, name, false, escape) else { return Err(unsupported) };
    if clauses.is_empty() {
        return Err(unsupported);
    }
    let upper = go_upper(&suffix);
    if ["TABLESPACE", "DATA DIRECTORY", "INDEX DIRECTORY", "PARTITION BY", "CONNECTION=", "SECONDARY_ENGINE", "SYSTEM VERSIONING"]
        .iter()
        .any(|option| upper.contains(option))
    {
        return Err(unsupported);
    }
    let (declared, _) = crate::mysql_catalog::create_table_fields(&definition, false, escape);
    verify_foreign_keys(limits, conn, database, name, &declared, tables).await?;
    crate::mysql_schema::without_auto_increment(&definition, false, escape).ok_or(unsupported)
}

/// `verifyMySQLBackupForeignKeys`: the catalog's foreign keys are exactly the declared ones, each referencing a
/// visible table of the same database.
async fn verify_foreign_keys(
    limits: &Limits,
    conn: &mut Conn,
    database: &str,
    name: &str,
    declared: &HashMap<String, usize>,
    tables: &HashSet<String>,
) -> Result<(), Fail> {
    let unsupported = Fail::MysqlBackupUnsupported;
    let (found, _) = rows(
        limits,
        conn,
        "SELECT CONSTRAINT_NAME,REFERENCED_TABLE_SCHEMA,REFERENCED_TABLE_NAME
		FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE WHERE
		TABLE_SCHEMA=? AND TABLE_NAME=? AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?
		AND REFERENCED_TABLE_NAME IS NOT NULL LIMIT 8193",
        &[database, name, database, name],
        8193,
    )
    .await
    .map_err(|_| unsupported)?;
    let mut counted: HashMap<String, usize> = HashMap::new();
    for key in &found {
        let (Some(constraint), Some(schema), Some(table)) = (text(key, 0), text(key, 1), text(key, 2)) else { return Err(unsupported) };
        let size = declared.get(&constraint).copied().unwrap_or(0);
        if schema != database || !tables.contains(&table) || size == 0 {
            return Err(unsupported);
        }
        let count = counted.entry(constraint).or_default();
        *count += 1;
        if *count > size {
            return Err(unsupported);
        }
    }
    if counted.len() != declared.len() || declared.iter().any(|(key, size)| counted.get(key) != Some(size)) {
        return Err(unsupported);
    }
    Ok(())
}

/// `mysqlDumpArguments`.
fn dump_arguments(flavor: &str, options: &Path, database: &str) -> Vec<String> {
    let mut args = vec![format!("--defaults-file={}", options.to_string_lossy())];
    if flavor == "mysql" {
        args.extend(["--no-login-paths", "--set-gtid-purged=OFF", "--skip-column-statistics"].map(str::to_owned));
    }
    args.extend(
        [
            "--single-transaction",
            "--quick",
            "--hex-blob",
            "--tz-utc",
            "--default-character-set=utf8mb4",
            "--no-tablespaces",
            "--skip-triggers",
            "--skip-routines",
            "--skip-events",
            "--skip-add-drop-table",
            "--skip-add-locks",
            "--skip-disable-keys",
            "--skip-lock-tables",
            "--skip-comments",
            "--",
        ]
        .map(str::to_owned),
    );
    args.push(database.to_owned());
    args
}

/// How the dump tool ended.
struct Dumped {
    success: bool,
    exceeded: bool,
    /// It wrote anything to standard error.
    warning: bool,
    size: u64,
    digest: [u8; 32],
}

/// Run the dump tool into `file`, hashing what it writes and noting any diagnostics.
async fn run_dump(limits: &Limits, mut command: tokio::process::Command, file: &mut tokio::fs::File) -> Result<Dumped, Fail> {
    limits.check()?;
    command.stderr(std::process::Stdio::piped());
    let Ok(mut child) = super::spawn(&mut command) else { return Ok(Dumped { success: false, exceeded: false, warning: false, size: 0, digest: [0; 32] }) };
    let (mut stdout, mut stderr) = (child.stdout.take(), child.stderr.take());
    let work = async {
        let output = async {
            let mut hash = Sha256::new();
            let (mut size, mut exceeded, mut broken) = (0u64, false, false);
            let mut buffer = vec![0; COPY_BUFFER];
            if let Some(stdout) = stdout.as_mut() {
                loop {
                    let read = match stdout.read(&mut buffer).await {
                        Ok(0) => break,
                        Ok(read) => read,
                        Err(_) => {
                            broken = true;
                            break;
                        }
                    };
                    if size + read as u64 > ARCHIVE_LIMIT {
                        exceeded = true;
                        break;
                    }
                    if file.write_all(&buffer[..read]).await.is_err() {
                        broken = true;
                        break;
                    }
                    hash.update(&buffer[..read]);
                    size += read as u64;
                }
            }
            drop(stdout.take());
            (size, exceeded, broken, hash.finalize().into())
        };
        let diagnostics = async {
            let mut warning = false;
            if let Some(stderr) = stderr.as_mut() {
                let mut buffer = [0u8; 4096];
                while let Ok(read) = stderr.read(&mut buffer).await {
                    if read == 0 {
                        break;
                    }
                    warning = true;
                }
            }
            warning
        };
        let ((size, exceeded, broken, digest), warning) = tokio::join!(output, diagnostics);
        let status = child.wait().await;
        Dumped { success: status.is_ok_and(|status| status.success()) && !exceeded && !broken, exceeded, warning, size, digest }
    };
    match limits.guard(work).await {
        Ok(dumped) => Ok(dumped),
        Err(reason) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(reason)
        }
    }
}

/// `dumpMySQLBackup`: the dump tool's logical snapshot of `database` into `archive`, checked against the inventory.
#[allow(clippy::too_many_arguments)]
async fn dump(
    limits: &Limits,
    tools: &Tools,
    flavor: &str,
    database: &str,
    scratch: &Scratch,
    options: &Path,
    archive: &Path,
    tables: &Inventory,
    case_mode: i64,
) -> Result<Manifest, Fail> {
    let file = super::create_private(archive).map_err(|_| Fail::BackupFailed)?;
    let mut file = tokio::fs::File::from_std(file);
    let args = dump_arguments(flavor, options, database);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let home = format!("HOME={}", scratch.0.to_string_lossy());
    let mut command = super::command(&tools.dump, &args, super::tool_directory(&tools.dump), &[home]);
    super::in_scratch(&mut command, &scratch.0);
    let dumped = run_dump(limits, command, &mut file).await;
    let closed = file.flush().await.is_ok();
    let dumped = dumped?;
    limits.check()?;
    if dumped.exceeded {
        return Err(Fail::TooLarge);
    }
    if !dumped.success || !closed || dumped.warning {
        return Err(Fail::BackupFailed);
    }
    if dumped.size == 0 {
        return Err(Fail::ArchiveInvalid);
    }
    // `verifyMySQLBackupOutput`: exactly the inventory's tables, in the subset a restore accepts.
    let plan = match read_plan(limits, archive, case_mode).await {
        Ok(plan) => plan,
        Err(_) => return Err(limits.or(Fail::MysqlBackupUnsupported)),
    };
    if plan.tables.len() != tables.len() || plan.tables.iter().any(|table| tables.get(&table.name).is_none_or(String::is_empty)) {
        return Err(Fail::ArchiveInvalid);
    }
    Ok(Manifest {
        version: 1,
        flavor: flavor.to_owned(),
        database: database.to_owned(),
        character_set: String::new(),
        collation: String::new(),
        sql_bytes: dumped.size as i64,
        sha256: hex(&dumped.digest),
    })
}

/// `stageMySQLBackup` while the fence is held.
#[allow(clippy::too_many_arguments)]
async fn stage_fenced(
    limits: &Limits,
    conn: &mut Conn,
    source: &Source,
    flavor: &str,
    tools: &Tools,
    scratch: &Scratch,
    options: &Path,
    archive: &Path,
) -> Result<Manifest, Fail> {
    let unsupported = Fail::MysqlBackupUnsupported;
    let (charset, collation) = database_defaults(limits, conn, flavor).await?;
    let tables = inventory(limits, conn, &source.database).await?;
    let found = row(limits, conn, "SELECT @@lower_case_table_names", &[]).await.map_err(|_| unsupported)?;
    let case_mode = integer(&found, 0).filter(|mode| (0..=2).contains(mode)).ok_or(unsupported)?;
    let mut manifest = dump(limits, tools, flavor, &source.database, scratch, options, archive, &tables, case_mode).await?;
    match inventory(limits, conn, &source.database).await {
        Ok(after) if after == tables => {}
        _ => return Err(unsupported),
    }
    match database_defaults(limits, conn, flavor).await {
        Ok((charset_after, collation_after)) if charset_after == charset && collation_after == collation => {}
        _ => return Err(unsupported),
    }
    (manifest.character_set, manifest.collation) = (charset, collation);
    Ok(manifest)
}

/// `stageMySQLBackup`: the verified dump in `archive` and its manifest.
async fn stage(limits: &Limits, source: &Source, scratch: &Scratch, archive: &Path) -> Result<Manifest, Fail> {
    limits.check()?;
    let settings = mysql::settings(source).map_err(|_| Fail::BackupFailed)?;
    let mut conn = match limits.guard(Conn::connect(source, &settings, TIMEOUT)).await {
        Ok(Ok(conn)) => conn,
        _ => return Err(Fail::BackupFailed),
    };
    let staged = async {
        let flavor = backup_flavor(limits, &mut conn).await?;
        let tools = find_tools(limits, flavor).await?;
        let options = utility_options(source, flavor, scratch)?;
        // The same session holds the DDL fence across the inventory, the snapshot and the final inventory check.
        let unlock = acquire_fence(limits, &mut conn, flavor).await?;
        let manifest = stage_fenced(limits, &mut conn, source, flavor, &tools, scratch, &options, archive).await;
        release_fence(&mut conn, unlock).await;
        manifest
    }
    .await;
    let _ = tokio::time::timeout(Duration::from_secs(1), conn.close()).await;
    staged
}

/// The framed backup stream (`nativeExportFrames` for a backup).
struct Frames {
    output: tokio::io::Stdout,
    started: bool,
    bytes: u64,
}

impl Frames {
    async fn start(&mut self, limits: &Limits) -> Result<(), Fail> {
        if !self.started {
            limits.guard(write_out(&mut self.output, BACKUP_MAGIC)).await??;
            self.started = true;
        }
        Ok(())
    }

    async fn write(&mut self, limits: &Limits, payload: &[u8]) -> Result<(), Fail> {
        if payload.len() as u64 > ARCHIVE_LIMIT - self.bytes {
            return Err(Fail::TooLarge);
        }
        let mut written = 0;
        while written < payload.len() {
            limits.check()?;
            self.start(limits).await?;
            let length = CHUNK_MAX.min(payload.len() - written);
            let mut frame = Vec::with_capacity(length + 4);
            frame.extend_from_slice(&(length as u32).to_be_bytes());
            frame.extend_from_slice(&payload[written..written + length]);
            limits.guard(write_out(&mut self.output, &frame)).await??;
            written += length;
            self.bytes += length as u64;
        }
        Ok(())
    }

    async fn finish(&mut self, limits: &Limits, count: u64) -> Result<(), Fail> {
        if count == 0 || count != self.bytes {
            return Err(Fail::ArchiveInvalid);
        }
        limits.check()?;
        self.start(limits).await?;
        limits.check()?;
        let mut trailer = [0u8; 8];
        trailer[4..].copy_from_slice(&(count as u32).to_be_bytes());
        limits.guard(write_out(&mut self.output, &trailer)).await?
    }
}

/// `writeMySQLBackup` for a request the decoder accepted.
pub(super) async fn backup(limits: &Limits, source: &Source) -> Result<(), Fail> {
    if !source.read_only || source.ca_certificate_pem.as_deref().unwrap_or_default().is_empty() {
        return Err(Fail::MysqlBackupUnsupported);
    }
    let scratch = Scratch::new("dataflect-mysql-backup-").ok_or(Fail::BackupFailed)?;
    let staged = scratch.0.join("snapshot.sql");
    let manifest = stage(limits, source, &scratch, &staged).await?;
    let data = crate::json::go_encode(&manifest).map_err(|_| Fail::ArchiveInvalid)?;
    if data.len() > MANIFEST_MAX {
        return Err(Fail::ArchiveInvalid);
    }
    let size = (MAGIC.len() + 4 + data.len()) as u64 + manifest.sql_bytes as u64;
    if size > ARCHIVE_LIMIT {
        return Err(Fail::TooLarge);
    }
    let mut file = tokio::fs::File::open(&staged).await.map_err(|_| Fail::ArchiveInvalid)?;
    limits.check()?;
    let mut frames = Frames { output: tokio::io::stdout(), started: false, bytes: 0 };
    frames.write(limits, MAGIC).await?;
    frames.write(limits, &(data.len() as u32).to_be_bytes()).await?;
    frames.write(limits, data.as_bytes()).await?;
    let mut buffer = vec![0; COPY_BUFFER];
    let mut copied = 0u64;
    loop {
        limits.check()?;
        let read = limits.guard(file.read(&mut buffer)).await?.map_err(|_| Fail::Failed)?;
        if read == 0 {
            break;
        }
        frames.write(limits, &buffer[..read]).await?;
        copied += read as u64;
    }
    if copied != manifest.sql_bytes as u64 {
        return Err(Fail::ArchiveInvalid);
    }
    limits.check()?;
    frames.finish(limits, size).await
}

// ---------------------------------------------------------------------------------------------------------------
// The restore subset of SQL.

/// A table of the archive (`mysqlRestoreTable`).
#[derive(Default)]
struct Table {
    name: String,
    fields: Vec<String>,
    /// The definition after `CREATE TABLE <name> `, without its foreign keys.
    declaration: String,
    /// Index names and whether each is unique.
    indexes: HashMap<String, bool>,
    checks: usize,
    named_checks: Vec<String>,
    foreign_keys: Vec<ForeignKey>,
    rows: usize,
}

/// `mysqlRestoreForeignKey`: the clause around its parent's name.
struct ForeignKey {
    name: String,
    parent: String,
    before: String,
    after: String,
}

/// `mysqlRestorePlan`.
#[derive(Default)]
struct Plan {
    tables: Vec<Table>,
    by_name: HashMap<String, usize>,
}

/// `mysqlRestoreSpace`.
fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

/// `mysqlRestoreQuoteEnd`: the end of a `'` literal with backslash escapes or a doubled-backtick identifier.
fn quote_end(text: &[u8], start: usize) -> Option<usize> {
    let quote = text[start];
    let mut index = start + 1;
    while index < text.len() {
        if quote == b'\'' && text[index] == b'\\' {
            index += 1;
        } else if text[index] == quote {
            if index + 1 < text.len() && text[index + 1] == quote {
                index += 2;
                continue;
            }
            return Some(index + 1);
        }
        index += 1;
    }
    None
}

/// `splitMySQLRestoreSQL`: the bytes consumed and the next statement or comment, or `None` for more input.
fn split(data: &[u8], eof: bool) -> Result<(usize, Option<&[u8]>), ()> {
    let mut start = 0;
    while start < data.len() && (space(data[start]) || data[start] == b';') {
        start += 1;
    }
    if start == data.len() {
        return Ok((start, None));
    }
    let rest = &data[start..];
    if rest.starts_with(b"/*") {
        if let Some(end) = crate::sql_check::find(&rest[2..], b"*/") {
            return Ok((start + end + 4, Some(&rest[..end + 4])));
        }
    } else if rest[0] == b'#' || rest.len() >= 3 && rest.starts_with(b"--") && space(rest[2]) {
        if let Some(end) = rest.iter().position(|byte| matches!(byte, b'\r' | b'\n')) {
            return Ok((start + end + 1, Some(&rest[..end])));
        }
        if eof {
            return Ok((data.len(), Some(rest)));
        }
    } else {
        let mut index = 0;
        while index < rest.len() {
            match rest[index] {
                b'\'' | b'`' => match quote_end(rest, index) {
                    Some(end) => index = end - 1,
                    None if eof => return Err(()),
                    None => return Ok((start, None)),
                },
                b';' => return Ok((start + index + 1, Some(&rest[..index]))),
                _ => {}
            }
            index += 1;
        }
    }
    if eof {
        return Err(());
    }
    Ok((start, None))
}

/// `mysqlRestoreSessionLine`: a dump prologue or epilogue directive, which the fixed session settings replace.
fn session_line(line: &str) -> bool {
    let normalized = go_upper(line).split_whitespace().collect::<Vec<_>>().join(" ");
    matches!(
        normalized.as_str(),
        "SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT"
            | "SET @OLD_CHARACTER_SET_RESULTS=@@CHARACTER_SET_RESULTS"
            | "SET @OLD_COLLATION_CONNECTION=@@COLLATION_CONNECTION"
            | "SET NAMES UTF8MB4"
            | "SET @OLD_TIME_ZONE=@@TIME_ZONE"
            | "SET TIME_ZONE='+00:00'"
            | "SET @OLD_UNIQUE_CHECKS=@@UNIQUE_CHECKS, UNIQUE_CHECKS=0"
            | "SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0"
            | "SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='NO_AUTO_VALUE_ON_ZERO'"
            | "SET @OLD_SQL_NOTES=@@SQL_NOTES, SQL_NOTES=0"
            | "SET @SAVED_CS_CLIENT = @@CHARACTER_SET_CLIENT"
            | "SET CHARACTER_SET_CLIENT = UTF8MB4"
            | "SET CHARACTER_SET_CLIENT = @SAVED_CS_CLIENT"
            | "SET @OLD_AUTOCOMMIT=@@AUTOCOMMIT, @@AUTOCOMMIT=0"
            | "COMMIT"
            | "SET AUTOCOMMIT=@OLD_AUTOCOMMIT"
            | "SET TIME_ZONE=@OLD_TIME_ZONE"
            | "SET SQL_MODE=@OLD_SQL_MODE"
            | "SET FOREIGN_KEY_CHECKS=@OLD_FOREIGN_KEY_CHECKS"
            | "SET UNIQUE_CHECKS=@OLD_UNIQUE_CHECKS"
            | "SET CHARACTER_SET_CLIENT=@OLD_CHARACTER_SET_CLIENT"
            | "SET CHARACTER_SET_RESULTS=@OLD_CHARACTER_SET_RESULTS"
            | "SET COLLATION_CONNECTION=@OLD_COLLATION_CONNECTION"
            | "SET SQL_NOTES=@OLD_SQL_NOTES"
    )
}

/// `mysqlRestoreCommentAllowed`: versioned comments only for the directives above and MariaDB's few markers.
fn comment_allowed(comment: &[u8]) -> bool {
    if comment.starts_with(b"/*!") {
        let body = String::from_utf8_lossy(&comment[3..comment.len() - 2]);
        let body = body.trim().trim_start_matches(|char: char| char.is_ascii_digit());
        return session_line(body);
    }
    if comment.starts_with(b"/*M!") {
        return matches!(
            comment,
            br"/*M!999999\- enable the sandbox mode */"
                | b"/*M!100616 SET @OLD_NOTE_VERBOSITY=@@NOTE_VERBOSITY, NOTE_VERBOSITY=0 */"
                | b"/*M!100616 SET NOTE_VERBOSITY=@OLD_NOTE_VERBOSITY */"
        );
    }
    // strings.ToUpper keeps the ASCII prefix and turns invalid bytes into U+FFFD.
    !(comment.len() >= 4 && comment.starts_with(b"/*") && comment[2].eq_ignore_ascii_case(&b'm') && comment[3] == b'!')
}

/// How reading the archive's statements stopped.
enum Scan {
    Stopped(Fail),
    Unsupported,
}

/// `scanMySQLRestoreSQL`: the archive's statements, without the comments and session directives it may hold.
struct Statements {
    file: tokio::fs::File,
    buffer: Vec<u8>,
    start: usize,
    eof: bool,
}

impl Statements {
    fn new(file: tokio::fs::File) -> Self {
        Self { file, buffer: Vec::new(), start: 0, eof: false }
    }

    /// The next token, as `bufio.Scanner` with the split function and a buffer of at most 8 MiB and a byte.
    async fn token(&mut self, limits: &Limits) -> Result<Option<Vec<u8>>, Scan> {
        loop {
            if self.start < self.buffer.len() || self.eof {
                let (advance, token) = split(&self.buffer[self.start..], self.eof).map_err(|()| Scan::Unsupported)?;
                let token = token.map(<[u8]>::to_vec);
                self.start += advance;
                if token.is_some() {
                    return Ok(token);
                }
                if advance > 0 {
                    continue;
                }
            }
            if self.eof {
                return Ok(None);
            }
            self.buffer.drain(..self.start);
            self.start = 0;
            if self.buffer.len() > STATEMENT_LIMIT {
                return Err(Scan::Unsupported);
            }
            // `backupReader` refuses to read once the context ended.
            if let Some(reason) = limits.stopped_now() {
                return Err(Scan::Stopped(reason));
            }
            let mut chunk = vec![0; (64 << 10).min(STATEMENT_LIMIT + 1 - self.buffer.len())];
            match limits.guard(self.file.read(&mut chunk)).await {
                Err(reason) => return Err(Scan::Stopped(reason)),
                Ok(Err(_)) => return Err(Scan::Unsupported),
                Ok(Ok(0)) => self.eof = true,
                Ok(Ok(read)) => self.buffer.extend_from_slice(&chunk[..read]),
            }
        }
    }

    /// The next statement to visit.
    async fn next(&mut self, limits: &Limits) -> Result<Option<String>, Scan> {
        while let Some(token) = self.token(limits).await? {
            if token.starts_with(b"/*") || crate::sql_check::line_comment(&token, false) {
                if !comment_allowed(&token) {
                    return Err(Scan::Unsupported);
                }
                continue;
            }
            let Ok(statement) = String::from_utf8(token) else { return Err(Scan::Unsupported) };
            if statement.contains('\0') {
                return Err(Scan::Unsupported);
            }
            if statement.len() < 128 && session_line(&statement) {
                continue;
            }
            return Ok(Some(statement));
        }
        Ok(None)
    }
}

/// `nativeSQLWriteLetter`.
fn letter(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphabetic()
}

/// `mysqlRestoreSQL`: a cursor over one statement.
struct Parser<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, pos: 0 }
    }

    fn bytes(&self) -> &'a [u8] {
        self.text.as_bytes()
    }

    fn peek(&mut self) -> u8 {
        while self.pos < self.text.len() && space(self.bytes()[self.pos]) {
            self.pos += 1;
        }
        self.bytes().get(self.pos).copied().unwrap_or(0)
    }

    fn take(&mut self, expected: u8) -> bool {
        if expected == 0 || self.peek() != expected {
            return false;
        }
        self.pos += 1;
        true
    }

    fn bare(&mut self) -> &'a str {
        let start = self.pos;
        if !letter(self.peek()) {
            self.pos = start;
            return "";
        }
        let start = self.pos;
        while self.pos < self.text.len() && crate::sql_check::keyword_char(self.bytes()[self.pos]) {
            self.pos += 1;
        }
        &self.text[start..self.pos]
    }

    fn word(&mut self, expected: &str) -> bool {
        let start = self.pos;
        if crate::migration::equal_fold(self.bare(), expected) {
            return true;
        }
        self.pos = start;
        false
    }

    fn identifier(&mut self) -> String {
        if self.peek() != b'`' {
            return String::new();
        }
        let start = self.pos;
        let Some(end) = crate::sql_check::quoted_end(self.bytes(), start, b'`', false) else { return String::new() };
        self.pos = end;
        let value = self.text[start + 1..end - 1].replace("``", "`");
        if value.len() > 256 || value.trim().is_empty() || value.chars().any(crate::policy::unsafe_character) {
            return String::new();
        }
        value
    }

    fn literal(&mut self) -> bool {
        let next = self.peek();
        if next == b'\'' {
            let Some(end) = crate::sql_check::quoted_end(self.bytes(), self.pos, next, true) else { return false };
            self.pos = end;
            return true;
        }
        if self.word("NULL") {
            return true;
        }
        let rest = &self.bytes()[self.pos..];
        if rest.starts_with(b"0x") || rest.starts_with(b"0X") {
            self.pos += 2;
            while self.pos < self.text.len() && self.bytes()[self.pos].is_ascii_hexdigit() {
                self.pos += 1;
            }
            // Dumps can spell an empty BLOB as 0x.
            return true;
        }
        let start = self.pos;
        while self.pos < self.text.len() && b"0123456789eE.+-".contains(&self.bytes()[self.pos]) {
            self.pos += 1;
        }
        self.pos > start && valid_number(&self.bytes()[start..self.pos])
    }

    fn unsigned(&mut self) -> bool {
        self.peek();
        let start = self.pos;
        while self.pos < self.text.len() && self.bytes()[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        self.text[start..self.pos].parse::<u64>().is_ok()
    }

    fn column(&mut self, table: &mut Table) -> bool {
        let kind = go_upper(self.bare());
        if !matches!(
            kind.as_str(),
            "BIT"
                | "TINYINT"
                | "SMALLINT"
                | "MEDIUMINT"
                | "INT"
                | "INTEGER"
                | "BIGINT"
                | "DECIMAL"
                | "NUMERIC"
                | "FLOAT"
                | "DOUBLE"
                | "REAL"
                | "DATE"
                | "TIME"
                | "DATETIME"
                | "TIMESTAMP"
                | "YEAR"
                | "CHAR"
                | "VARCHAR"
                | "BINARY"
                | "VARBINARY"
                | "TINYTEXT"
                | "TEXT"
                | "MEDIUMTEXT"
                | "LONGTEXT"
                | "TINYBLOB"
                | "BLOB"
                | "MEDIUMBLOB"
                | "LONGBLOB"
                | "JSON"
        ) {
            return false;
        }
        if self.take(b'(') && (!self.unsigned() || self.take(b',') && !self.unsigned() || !self.take(b')')) {
            return false;
        }
        loop {
            if self.word("UNSIGNED") || self.word("ZEROFILL") || self.word("NULL") || self.word("AUTO_INCREMENT") {
                continue;
            }
            if self.word("NOT") {
                if !self.word("NULL") {
                    return false;
                }
            } else if self.word("DEFAULT") {
                if !self.literal() && !self.timestamp() {
                    return false;
                }
            } else if self.word("ON") {
                if !self.word("UPDATE") || !self.timestamp() {
                    return false;
                }
            } else if self.word("COMMENT") {
                if self.peek() != b'\'' || !self.literal() {
                    return false;
                }
            } else if self.word("CHARACTER") {
                if !self.word("SET") || self.bare().is_empty() {
                    return false;
                }
            } else if self.word("COLLATE") {
                if self.bare().is_empty() {
                    return false;
                }
            } else if self.word("CHECK") {
                if !self.check() {
                    return false;
                }
                table.checks += 1;
            } else {
                return true;
            }
        }
    }

    fn timestamp(&mut self) -> bool {
        if !self.word("CURRENT_TIMESTAMP") {
            return false;
        }
        !self.take(b'(') || self.take(b')') || self.unsigned() && self.take(b')')
    }

    fn columns(&mut self, index: bool) -> bool {
        if !self.take(b'(') {
            return false;
        }
        loop {
            if self.identifier().is_empty() {
                return false;
            }
            if index && self.take(b'(') && (!self.unsigned() || !self.take(b')')) {
                return false;
            }
            if index && !self.word("ASC") {
                self.word("DESC");
            }
            if !self.take(b',') {
                return self.take(b')');
            }
        }
    }

    fn key(&mut self, table: &mut Table) -> bool {
        let (name, unique) = if self.word("PRIMARY") {
            if !self.word("KEY") {
                return false;
            }
            ("PRIMARY".to_owned(), true)
        } else if self.word("UNIQUE") {
            if !self.word("KEY") {
                return false;
            }
            (self.identifier(), true)
        } else if self.word("KEY") {
            (self.identifier(), false)
        } else {
            return false;
        };
        if name.is_empty() || table.indexes.contains_key(&name) || !self.columns(true) {
            return false;
        }
        if self.word("USING") && !self.word("BTREE") {
            return false;
        }
        if self.word("COMMENT") && (self.peek() != b'\'' || !self.literal()) {
            return false;
        }
        table.indexes.insert(name, unique);
        true
    }

    fn check(&mut self) -> bool {
        self.take(b'(') && self.check_expression(0) && self.take(b')')
    }

    fn check_expression(&mut self, depth: usize) -> bool {
        if depth >= 32 || !self.check_operand(depth) {
            return false;
        }
        let compare = if self.take(b'=') {
            true
        } else if self.take(b'<') {
            if !self.take(b'=') {
                self.take(b'>');
            }
            true
        } else if self.take(b'>') {
            self.take(b'=');
            true
        } else if self.take(b'!') {
            if !self.take(b'=') {
                return false;
            }
            true
        } else {
            false
        };
        if compare && !self.check_operand(depth) {
            return false;
        }
        if !compare && self.word("IS") {
            self.word("NOT");
            if !self.word("NULL") {
                return false;
            }
        }
        if self.word("AND") || self.word("OR") {
            return self.check_expression(depth + 1);
        }
        true
    }

    fn check_operand(&mut self, depth: usize) -> bool {
        if self.take(b'(') {
            return self.check_expression(depth + 1) && self.take(b')');
        }
        if !self.identifier().is_empty() || self.literal() {
            return true;
        }
        // Fixed built-ins only, with one unqualified column argument.
        if !self.word("CHAR_LENGTH") && !self.word("LENGTH") && !self.word("OCTET_LENGTH") && !self.word("JSON_VALID") {
            return false;
        }
        self.bytes().get(self.pos) == Some(&b'(') && self.take(b'(') && !self.identifier().is_empty() && self.take(b')')
    }

    fn foreign_key(&mut self, start: usize, name: String) -> Option<ForeignKey> {
        if !self.word("FOREIGN") || !self.word("KEY") || !self.columns(false) || !self.word("REFERENCES") {
            return None;
        }
        self.peek();
        let parent_at = self.pos;
        let parent = self.identifier();
        let parent_end = self.pos;
        if parent.is_empty() || !self.columns(false) {
            return None;
        }
        while self.word("ON") {
            if !self.word("DELETE") && !self.word("UPDATE") {
                return None;
            }
            let action = self.word("CASCADE") || self.word("RESTRICT") || self.word("SET") && self.word("NULL") || self.word("NO") && self.word("ACTION");
            if !action {
                return None;
            }
        }
        Some(ForeignKey { name, parent, before: self.text[start..parent_at].to_owned(), after: self.text[parent_end..self.pos].to_owned() })
    }
}

/// `validMySQLRestoreNumber`: `[+-]?(digits[.digits*]|.digits)([eE][+-]?digits)?`.
fn valid_number(text: &[u8]) -> bool {
    let mut index = usize::from(matches!(text.first(), Some(b'+' | b'-')));
    let digits = |from: usize| text[from..].iter().take_while(|byte| byte.is_ascii_digit()).count();
    let whole = digits(index);
    index += whole;
    if whole > 0 {
        if text.get(index) == Some(&b'.') {
            index += 1;
            index += digits(index);
        }
    } else {
        if text.get(index) != Some(&b'.') {
            return false;
        }
        index += 1;
        let fraction = digits(index);
        if fraction == 0 {
            return false;
        }
        index += fraction;
    }
    if matches!(text.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(text.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        let exponent = digits(index);
        if exponent == 0 {
            return false;
        }
        index += exponent;
    }
    index == text.len()
}

/// `parseMySQLRestoreDDL` after `CREATE`.
fn parse_ddl(p: &mut Parser) -> Option<Table> {
    if !p.word("TABLE") {
        return None;
    }
    let name = p.identifier();
    if name.is_empty() || !p.take(b'(') {
        return None;
    }
    let mut table = Table { name, ..Table::default() };
    let mut entries = Vec::new();
    loop {
        p.peek();
        let start = p.pos;
        if p.word("CONSTRAINT") {
            let name = p.identifier();
            if name.is_empty() {
                return None;
            }
            if p.word("CHECK") {
                if !p.check() {
                    return None;
                }
                table.checks += 1;
                table.named_checks.push(name);
                entries.push(p.text[start..p.pos].trim().to_owned());
            } else {
                let key = p.foreign_key(start, name)?;
                table.foreign_keys.push(key);
            }
        } else if p.word("CHECK") {
            if !p.check() {
                return None;
            }
            table.checks += 1;
            entries.push(p.text[start..p.pos].trim().to_owned());
        } else {
            let field = p.identifier();
            if !field.is_empty() {
                if !p.column(&mut table) {
                    return None;
                }
                table.fields.push(field);
            } else if !p.key(&mut table) {
                return None;
            }
            entries.push(p.text[start..p.pos].trim().to_owned());
        }
        if !p.take(b',') {
            break;
        }
    }
    if table.fields.is_empty() || !p.take(b')') {
        return None;
    }
    let options_start = p.pos;
    let mut engine = false;
    while p.peek() != 0 {
        if p.word("ENGINE") {
            if engine || !p.take(b'=') || !p.word("InnoDB") {
                return None;
            }
            engine = true;
        } else if p.word("AUTO_INCREMENT") {
            if !p.take(b'=') || !p.unsigned() {
                return None;
            }
        } else if p.word("DEFAULT") {
            if !p.word("CHARSET") || !p.take(b'=') || p.bare().is_empty() {
                return None;
            }
        } else if p.word("COLLATE") {
            if !p.take(b'=') || p.bare().is_empty() {
                return None;
            }
        } else if p.word("COMMENT") {
            if !p.take(b'=') || p.peek() != b'\'' || !p.literal() {
                return None;
            }
        } else {
            return None;
        }
    }
    table.declaration = format!("({}){}", entries.join(", "), &p.text[options_start..]);
    engine.then_some(table)
}

/// `parseMySQLRestoreInsert` after `INSERT`: the table, the statement after its name and the row count.
fn parse_insert<'a>(p: &mut Parser<'a>, plan: &Plan) -> Option<(usize, &'a str, usize)> {
    if !p.word("INTO") {
        return None;
    }
    let index = *plan.by_name.get(&p.identifier())?;
    let table = &plan.tables[index];
    let start = p.pos;
    if p.take(b'(') {
        for (position, field) in table.fields.iter().enumerate() {
            if position > 0 && !p.take(b',') || p.identifier() != *field {
                return None;
            }
        }
        if !p.take(b')') {
            return None;
        }
    }
    if !p.word("VALUES") {
        return None;
    }
    for rows in 1..=ROW_LIMIT {
        if !p.take(b'(') {
            break;
        }
        for position in 0..table.fields.len() {
            if position > 0 && !p.take(b',') || !p.literal() {
                return None;
            }
        }
        if !p.take(b')') {
            break;
        }
        if !p.take(b',') {
            return (p.peek() == 0).then_some((index, &p.text[start..], rows));
        }
    }
    None
}

/// `readMySQLRestorePlan`: the archive's tables and row counts, in the subset a restore accepts.
async fn read_plan(limits: &Limits, path: &Path, case_mode: i64) -> Result<Plan, Fail> {
    let unsupported = Fail::MysqlRestoreUnsupported;
    let file = tokio::fs::File::open(path).await.map_err(|_| Fail::Failed)?;
    let mut statements = Statements::new(file);
    let mut plan = Plan::default();
    let mut keys = HashSet::new();
    let (mut rows, mut ddl_bytes) = (0usize, 0usize);
    let scanned: Result<(), Fail> = async {
        loop {
            let statement = match statements.next(limits).await {
                Ok(Some(statement)) => statement,
                Ok(None) => return Ok(()),
                Err(Scan::Stopped(reason)) => return Err(reason),
                Err(Scan::Unsupported) => return Err(unsupported),
            };
            let mut parser = Parser::new(&statement);
            if parser.word("CREATE") {
                let table = parse_ddl(&mut parser);
                let Some(table) = table.filter(|_| plan.tables.len() < TABLE_LIMIT && statement.len() <= DDL_SIZE_LIMIT - ddl_bytes) else {
                    return Err(unsupported);
                };
                let mut key = table.name.clone();
                if case_mode != 0 {
                    // Cross-vendor folding of non-ASCII identifiers is outside this archive subset.
                    if !key.is_ascii() || case_mode == 1 && key != key.to_lowercase() {
                        return Err(unsupported);
                    }
                    key = key.to_lowercase();
                }
                if !keys.insert(key) {
                    return Err(unsupported);
                }
                ddl_bytes += statement.len();
                plan.by_name.insert(table.name.clone(), plan.tables.len());
                plan.tables.push(table);
            } else if parser.word("INSERT") {
                let Some((index, _, count)) = parse_insert(&mut parser, &plan) else { return Err(unsupported) };
                if count > ROW_LIMIT - rows {
                    return Err(unsupported);
                }
                plan.tables[index].rows += count;
                rows += count;
            } else {
                return Err(unsupported);
            }
        }
    }
    .await;
    limits.check()?;
    scanned?;
    if plan.tables.is_empty() || plan.tables.iter().any(|table| table.foreign_keys.iter().any(|key| !plan.by_name.contains_key(&key.parent))) {
        return Err(unsupported);
    }
    Ok(plan)
}

// ---------------------------------------------------------------------------------------------------------------
// Restore.

/// `mysqlRestoreTarget`: the server and login a review is bound to.
#[derive(Serialize)]
#[allow(non_snake_case)]
struct Target {
    Flavor: String,
    Version: String,
    Account: String,
    CaseMode: i64,
    Hostname: String,
    ServerID: u64,
    InstanceID: String,
}

/// `validMySQLRestoreDatabase`: a lowercase name that no case mode folds.
fn valid_database(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && name != "mysql"
        && name != "sys"
}

/// `validMySQLRestoreCollation`.
fn valid_collation(collation: &str) -> bool {
    collation.len() > "utf8mb4_".len()
        && collation.len() <= 64
        && collation.starts_with("utf8mb4_")
        && collation.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// The manifest of a staged archive.
struct Staged {
    flavor: String,
    character_set: String,
    collation: String,
    /// The digest of the header, the manifest and the SQL.
    digest: [u8; 32],
    size: i64,
}

/// `mysqlRestoreArchiveError`.
fn archive_error(limits: &Limits) -> Fail {
    limits.or(Fail::RestoreArchive)
}

/// `stageMySQLRestoreArchive`: the rest of stdin, a manifest and the SQL it describes, written to `path`.
async fn stage_archive(limits: &Limits, path: &Path, input: &mut tokio::io::Stdin) -> Result<Staged, Fail> {
    let mut header = [0u8; 12];
    match limits.guard(input.read_exact(&mut header)).await {
        Ok(Ok(_)) if &header[..8] == MAGIC => {}
        _ => return Err(archive_error(limits)),
    }
    let length = u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
    if length == 0 || length > MANIFEST_MAX {
        return Err(Fail::RestoreArchive);
    }
    let mut raw = vec![0; length];
    if !matches!(limits.guard(input.read_exact(&mut raw)).await, Ok(Ok(_))) {
        return Err(archive_error(limits));
    }
    let manifest =
        std::str::from_utf8(&raw).ok().filter(|_| crate::import_values::valid_surrogates(&raw)).and_then(manifest_fields).ok_or(Fail::RestoreArchive)?;
    let header_size = (header.len() + raw.len()) as i64;
    if manifest.sql_bytes > ARCHIVE_LIMIT as i64 - header_size {
        return Err(Fail::TooLarge);
    }
    let file = super::create_private(path).map_err(|_| Fail::Failed)?;
    let mut file = tokio::fs::File::from_std(file);
    let (mut sql_hash, mut archive_hash) = (Sha256::new(), Sha256::new());
    archive_hash.update(header);
    archive_hash.update(&raw);
    let copy = async {
        let mut buffer = vec![0; COPY_BUFFER];
        let mut size = 0i64;
        while size < manifest.sql_bytes {
            let want = buffer.len().min((manifest.sql_bytes - size) as usize);
            let read = match input.read(&mut buffer[..want]).await {
                Ok(0) => break,
                Ok(read) => read,
                Err(_) => return None,
            };
            file.write_all(&buffer[..read]).await.ok()?;
            sql_hash.update(&buffer[..read]);
            archive_hash.update(&buffer[..read]);
            size += read as i64;
        }
        let mut tail = [0u8; 1];
        let at_end = matches!(input.read(&mut tail).await, Ok(0));
        Some((size, at_end))
    };
    let copied = limits.guard(copy).await;
    let closed = file.flush().await.is_ok();
    let Ok(Some((size, at_end))) = copied else { return Err(archive_error(limits)) };
    if !closed || size != manifest.sql_bytes || !at_end || hex(&sql_hash.finalize()) != manifest.sha256 {
        return Err(archive_error(limits));
    }
    Ok(Staged {
        flavor: manifest.flavor,
        character_set: manifest.character_set,
        collation: manifest.collation,
        digest: archive_hash.finalize().into(),
        size: header_size + size,
    })
}

/// The manifest's fields as `decodeRestoreObject` reads them: unique known keys, no nulls, values of the right type.
struct ManifestFields {
    flavor: String,
    character_set: String,
    collation: String,
    sql_bytes: i64,
    sha256: String,
}

fn manifest_fields(raw: &str) -> Option<ManifestFields> {
    if !crate::request::strict_deep(raw.as_bytes()) {
        return None;
    }
    let serde_json::Value::Object(object) = serde_json::from_str::<serde_json::Value>(raw).ok()? else { return None };
    let (mut version, mut flavor, mut database, mut sql_bytes, mut sha256, mut charset, mut collation) =
        (0i64, String::new(), String::new(), 0i64, String::new(), String::new(), String::new());
    for (key, value) in &object {
        let string = || value.as_str().map(str::to_owned);
        match key.as_str() {
            "version" => version = value.as_i64().filter(|number| i32::try_from(*number).is_ok() || cfg!(target_pointer_width = "64"))?,
            "sql_bytes" => sql_bytes = value.as_i64()?,
            "flavor" => flavor = string()?,
            "database" => database = string()?,
            "sha256" => sha256 = string()?,
            "character_set" => charset = string()?,
            "collation" => collation = string()?,
            _ => return None,
        }
    }
    let valid = version == 1
        && (flavor == "mysql" || flavor == "mariadb")
        && crate::data::valid_identifier(&database)
        && sql_bytes > 0
        && crate::migration::valid_digest(&sha256)
        && charset == "utf8mb4"
        && valid_collation(&collation);
    valid.then_some(ManifestFields { flavor, character_set: charset, collation, sql_bytes, sha256 })
}

/// `mysqlRestoreGrantRecipient`: `account` exactly, with only what a global grant line may add.
fn grant_recipient(mut text: &str, account: &str, global: bool) -> bool {
    let read_part = |text: &mut &str| -> Option<String> {
        let first = *text.as_bytes().first()?;
        if first != b'`' && first != b'\'' {
            return None;
        }
        let end = crate::sql_check::quoted_end(text.as_bytes(), 0, first, first == b'\'')?;
        if text[..end].contains('\\') {
            return None;
        }
        let quote = &text[..1];
        let value = text[1..end - 1].replace(&format!("{quote}{quote}"), quote);
        *text = &text[end..];
        Some(value)
    };
    let Some(user) = read_part(&mut text) else { return false };
    let Some(rest) = text.strip_prefix('@') else { return false };
    text = rest;
    let Some(host) = read_part(&mut text) else { return false };
    if format!("{user}@{host}") != account {
        return false;
    }
    if global {
        if let Some(rest) = text.strip_prefix(" IDENTIFIED BY PASSWORD ") {
            text = rest;
            if read_part(&mut text).is_none() {
                return false;
            }
        }
        if text == " REQUIRE SSL" || text == " REQUIRE X509" {
            return true;
        }
    }
    text.is_empty()
}

/// `mysqlRestoreGrantsAllowed`: usage on the server, SELECT on the maintenance database, and exactly what a restore
/// needs on the destination.
fn grants_allowed(grants: &[String], account: &str, maintenance: &str, destination: &str) -> bool {
    const GLOBAL: &str = "*.*";
    let (maintenance, destination) = (format!("{}.*", quote(maintenance)), format!("{}.*", quote(destination)));
    let mut seen = HashSet::new();
    for grant in grants {
        let Some(text) = grant.strip_prefix("GRANT ") else { return false };
        // Role and proxy assignments do not have this shape.
        let Some((permissions, scope)) = text.split_once(" ON ") else { return false };
        let Some((scope, recipient)) = scope.split_once(" TO ") else { return false };
        if seen.contains(scope) || !grant_recipient(recipient, account, scope == GLOBAL) {
            return false;
        }
        seen.insert(scope.to_owned());
        if scope == GLOBAL {
            if permissions != "USAGE" {
                return false;
            }
        } else if scope == maintenance {
            if permissions != "SELECT" {
                return false;
            }
        } else if scope == destination {
            let mut expected: HashSet<&str> = ["CREATE", "SELECT", "INSERT", "ALTER", "REFERENCES"].into();
            if !permissions.split(", ").all(|permission| expected.remove(permission)) || !expected.is_empty() {
                return false;
            }
        } else {
            return false;
        }
    }
    seen.contains(GLOBAL) && seen.contains(&maintenance) && seen.contains(&destination)
}

/// `inspectMySQLRestoreTarget`: a supported server, a login with no role or default privileges beyond the restore's,
/// and a destination that does not exist yet.
async fn inspect(limits: &Limits, conn: &mut Conn, maintenance: &Source, destination: &str) -> Result<Target, Fail> {
    let flavor = backup_flavor(limits, conn).await.map_err(|_| Fail::MysqlRestoreUnsupported)?;
    let found = row(
        limits,
        conn,
        "SELECT VERSION(),CURRENT_USER(),CURRENT_ROLE(),DATABASE(),
		@@lower_case_table_names,@@hostname,@@server_id",
        &[],
    )
    .await
    .map_err(|step| step.failure(limits))?;
    let scanned =
        (|| Some((text(&found, 0)?, text(&found, 1)?, text(&found, 3)?, integer(&found, 4)?, text(&found, 5)?, text(&found, 6)?.parse::<u64>().ok()?)))();
    let Some((version, account, database, case_mode, hostname, server_id)) = scanned else { return Err(limits.or(Fail::Failed)) };
    let role = text(&found, 2);
    let user = account.split_once('@').map(|(user, _)| user);
    if user != Some(maintenance.user.as_str()) || database != maintenance.database || !(0..=2).contains(&case_mode) || role.is_some_and(|role| role != "NONE") {
        return Err(Fail::Permissions);
    }
    let mut instance = String::new();
    if flavor == "mysql" {
        let found = row(limits, conn, "SELECT @@server_uuid,@@mandatory_roles,@@sql_generate_invisible_primary_key", &[]).await;
        let checked = found.ok().and_then(|found| Some((text(&found, 0)?, text(&found, 1)?, boolean(&found, 2)?)));
        match checked {
            Some((uuid, roles, false)) if roles.is_empty() => instance = uuid,
            _ => return Err(Fail::Permissions),
        }
    }
    let (grants, more) = rows(limits, conn, "SHOW GRANTS", &[], 4).await.map_err(|step| step.failure(limits))?;
    let mut lines = Vec::with_capacity(grants.len());
    for grant in &grants {
        match text(grant, 0) {
            Some(line) if line.len() <= 4096 => lines.push(line),
            _ => return Err(Fail::Permissions),
        }
    }
    if more || !grants_allowed(&lines, &account, &maintenance.database, destination) {
        return Err(Fail::Permissions);
    }
    let found = row(
        limits,
        conn,
        "SELECT EXISTS (SELECT 1 FROM INFORMATION_SCHEMA.SCHEMATA
		WHERE CASE @@lower_case_table_names WHEN 0 THEN BINARY SCHEMA_NAME=BINARY ?
		 ELSE BINARY LOWER(SCHEMA_NAME)=BINARY ? END)",
        &[destination, destination],
    )
    .await
    .map_err(|step| step.failure(limits))?;
    match boolean(&found, 0) {
        Some(false) => {}
        Some(true) => return Err(Fail::Occupied),
        None => return Err(limits.or(Fail::Failed)),
    }
    Ok(Target {
        Flavor: flavor.to_owned(),
        Version: version,
        Account: account,
        CaseMode: case_mode,
        Hostname: hostname,
        ServerID: server_id,
        InstanceID: instance,
    })
}

/// `mysqlRestoreDigest`: the connection without credentials, the server and login, the archive, TLS trust and the
/// review.
fn restore_digest(maintenance: &Source, target: &Target, archive: &[u8; 32], review: &Review) -> String {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Bound<'a> {
        Version: u8,
        Config: crate::data::LayoutSource<'a>,
        Target: &'a Target,
        Archive: [u8; 32],
        Trust: [u8; 32],
        Review: &'a Review,
    }
    let trust =
        format!("{}\0{}", maintenance.ca_certificate_pem.as_deref().unwrap_or_default(), maintenance.client_certificate_pem.as_deref().unwrap_or_default());
    let encoded = crate::json::go_encode(&Bound {
        Version: 1,
        Config: crate::data::LayoutSource::of(maintenance, false),
        Target: target,
        Archive: *archive,
        Trust: Sha256::digest(trust.as_bytes()).into(),
        Review: review,
    })
    .unwrap_or_default();
    hex(&Sha256::digest(encoded.as_bytes()))
}

/// `preparedMySQLRestore`.
struct Prepared {
    conn: Conn,
    plan: Plan,
    collation: String,
    flavor: String,
    path: PathBuf,
    review: Review,
    // Last, so the archive goes after everything that reads it.
    _scratch: Scratch,
}

/// `prepareMySQLRestore`: the checked request, the staged archive and its plan, and the inspected server.
async fn prepare(limits: &Limits, maintenance: &Source, input: &mut tokio::io::Stdin, destination: &str, environment: &str) -> Result<Prepared, Fail> {
    if maintenance.uses_ssh()
        || maintenance.ca_certificate_pem.as_deref().unwrap_or_default().is_empty()
        || maintenance.port == 0
        || maintenance.user.is_empty()
        || !valid_database(&maintenance.database)
        || !valid_database(destination)
        || maintenance.database == destination
        || crate::policy::normalized_host(&maintenance.host).is_none()
    {
        return Err(Fail::RestoreInvalid);
    }
    authorize(maintenance, destination, environment)?;
    let scratch = Scratch::new("dataflect-mysql-restore-").ok_or(Fail::Failed)?;
    let path = scratch.0.join("snapshot.sql");
    let staged = stage_archive(limits, &path, input).await?;
    // `connectMySQLRestore`: the profile's session time zone is not applied.
    let source = maintenance.without_session_time_zone();
    let settings = match mysql::settings(&source) {
        Ok(settings) => settings,
        Err(crate::issue::Issue::Failed) => return Err(limits.or(Fail::Failed)),
        Err(_) => return Err(Fail::RestoreInvalid),
    };
    let mut conn = match limits.guard(Conn::connect(&source, &settings, TIMEOUT)).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(_)) => return Err(limits.or(Fail::Failed)),
        Err(reason) => return Err(reason),
    };
    let target = inspect(limits, &mut conn, maintenance, destination).await?;
    if target.Flavor != staged.flavor {
        return Err(Fail::MysqlRestoreUnsupported);
    }
    if !matches!(collation_exists(limits, &mut conn, &target.Flavor, &staged.character_set, &staged.collation).await, Ok(true)) {
        return Err(Fail::MysqlRestoreUnsupported);
    }
    let plan = read_plan(limits, &path, target.CaseMode).await?;
    let mut review = Review {
        destination: destination.to_owned(),
        environment: environment.to_owned(),
        digest: String::new(),
        bytes: staged.size,
        objects: Some(plan.tables.len() as i64),
    };
    review.digest = restore_digest(maintenance, &target, &staged.digest, &review);
    Ok(Prepared { conn, plan, collation: staged.collation, flavor: target.Flavor, path, review, _scratch: scratch })
}

/// `checkMySQLRestoreWarnings`: the last statement left no warning or note.
async fn check_warnings(limits: &Limits, conn: &mut Conn) -> Result<(), Fail> {
    match rows(limits, conn, "SHOW WARNINGS LIMIT 1", &[], 1).await {
        Ok((found, _)) if found.is_empty() => Ok(()),
        Ok(_) => Err(limits.or(Fail::Failed)),
        Err(step) => Err(step.failure(limits)),
    }
}

/// `execMySQLRestoreDDL`: a definition statement and no warnings. A failure that is not the server's leaves the
/// outcome unknown.
async fn exec_ddl(limits: &Limits, conn: &mut Conn, statement: &str, outcome: &Cell<Outcome>) -> Result<(), Fail> {
    limits.check()?;
    match exec(limits, conn, statement).await {
        Ok(Ok(())) => {}
        Ok(Err(Error::Server { .. })) => return Err(limits.or(Fail::Failed)),
        Ok(Err(_)) => {
            outcome.set(Outcome::Unknown);
            return Err(limits.or(Fail::Failed));
        }
        Err(reason) => {
            outcome.set(Outcome::Unknown);
            return Err(reason);
        }
    }
    check_warnings(limits, conn).await
}

/// `applyMySQLRestoreData`: every row in one transaction, each INSERT changing exactly its rows without warnings.
async fn apply_data(limits: &Limits, p: &mut Prepared, maintenance: &Source, review: &Review, database: &str, outcome: &Cell<Outcome>) -> Result<(), Fail> {
    let file = tokio::fs::File::open(&p.path).await.map_err(|_| Fail::Failed)?;
    if !matches!(exec(limits, &mut p.conn, "START TRANSACTION").await, Ok(Ok(()))) {
        return Err(limits.or(Fail::Failed));
    }
    let mut statements = Statements::new(file);
    let replayed: Result<(), Fail> = async {
        loop {
            let statement = match statements.next(limits).await {
                Ok(Some(statement)) => statement,
                Ok(None) => return Ok(()),
                Err(Scan::Stopped(reason)) => return Err(reason),
                Err(Scan::Unsupported) => return Err(limits.or(Fail::MysqlRestoreUnsupported)),
            };
            let mut parser = Parser::new(&statement);
            // The definitions were validated and created before this transaction.
            if parser.word("CREATE") {
                continue;
            }
            if !parser.word("INSERT") {
                return Err(limits.or(Fail::MysqlRestoreUnsupported));
            }
            let Some((index, tail, count)) = parse_insert(&mut parser, &p.plan) else { return Err(limits.or(Fail::MysqlRestoreUnsupported)) };
            let insert = format!("INSERT INTO {}.{} {tail}", database, quote(&p.plan.tables[index].name));
            match exec(limits, &mut p.conn, &insert).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return Err(limits.or(Fail::Failed)),
                Err(reason) => return Err(reason),
            }
            if p.conn.affected_rows() != count as u64 {
                return Err(Fail::Failed);
            }
            check_warnings(limits, &mut p.conn).await?;
        }
    }
    .await;
    if let Err(fail) = replayed {
        // The deferred rollback.
        let _ = exec(limits, &mut p.conn, "ROLLBACK").await;
        return Err(fail);
    }
    authorize(maintenance, &review.destination, &review.environment)?;
    if !matches!(exec(limits, &mut p.conn, "COMMIT").await, Ok(Ok(()))) {
        outcome.set(Outcome::Unknown);
        return Err(limits.or(Fail::Failed));
    }
    Ok(())
}

/// `verifyMySQLRestoredTable`: the columns in order, the indexes with their uniqueness, and the constraints.
async fn verify_table(limits: &Limits, conn: &mut Conn, destination: &str, table: &Table) -> Result<(), Fail> {
    let failed = |step: Step| step.failure(limits);
    let (columns, _) = rows(
        limits,
        conn,
        "SELECT COLUMN_NAME FROM INFORMATION_SCHEMA.COLUMNS
		WHERE BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?
		ORDER BY ORDINAL_POSITION",
        &[destination, &table.name],
        usize::MAX,
    )
    .await
    .map_err(failed)?;
    if columns.len() != table.fields.len() || columns.iter().zip(&table.fields).any(|(column, field)| text(column, 0).as_ref() != Some(field)) {
        return Err(limits.or(Fail::Failed));
    }
    let (indexes, _) = rows(
        limits,
        conn,
        "SELECT DISTINCT BINARY INDEX_NAME,NON_UNIQUE
		FROM INFORMATION_SCHEMA.STATISTICS WHERE BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?",
        &[destination, &table.name],
        usize::MAX,
    )
    .await
    .map_err(failed)?;
    for index in &indexes {
        let (Some(name), Some(non_unique)) = (text(index, 0), boolean(index, 1)) else { return Err(limits.or(Fail::Failed)) };
        match table.indexes.get(&name) {
            Some(unique) if *unique != non_unique => {}
            _ => return Err(limits.or(Fail::Failed)),
        }
    }
    if indexes.len() != table.indexes.len() {
        return Err(limits.or(Fail::Failed));
    }
    let (constraints, _) = rows(
        limits,
        conn,
        "SELECT CONSTRAINT_NAME,CONSTRAINT_TYPE FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS
		WHERE BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?
		  AND CONSTRAINT_TYPE IN ('CHECK','FOREIGN KEY')",
        &[destination, &table.name],
        usize::MAX,
    )
    .await
    .map_err(failed)?;
    let (mut checks, mut keys) = (HashSet::new(), HashSet::new());
    for constraint in &constraints {
        let (Some(name), Some(kind)) = (text(constraint, 0), text(constraint, 1)) else { return Err(limits.or(Fail::Failed)) };
        if kind == "CHECK" {
            checks.insert(name);
        } else {
            keys.insert(name);
        }
    }
    if checks.len() != table.checks
        || keys.len() != table.foreign_keys.len()
        || table.named_checks.iter().any(|name| !checks.contains(name))
        || table.foreign_keys.iter().any(|key| !keys.contains(&key.name))
    {
        return Err(limits.or(Fail::Failed));
    }
    Ok(())
}

/// `verifyMySQLRestoredTarget`: exactly the archive's tables, each InnoDB, as declared and with its rows.
async fn verify_target(limits: &Limits, p: &mut Prepared, destination: &str, database: &str) -> Result<(), Fail> {
    let found = row(limits, &mut p.conn, "SELECT COUNT(*) FROM INFORMATION_SCHEMA.TABLES\n\t\tWHERE BINARY TABLE_SCHEMA=BINARY ?", &[destination])
        .await
        .map_err(|step| step.failure(limits))?;
    if integer(&found, 0) != Some(p.plan.tables.len() as i64) {
        return Err(limits.or(Fail::Failed));
    }
    for table in &p.plan.tables {
        let found = row(
            limits,
            &mut p.conn,
            "SELECT t.ENGINE
			FROM INFORMATION_SCHEMA.TABLES t WHERE BINARY t.TABLE_SCHEMA=BINARY ?
			AND BINARY t.TABLE_NAME=BINARY ? AND t.TABLE_TYPE='BASE TABLE'",
            &[destination, &table.name],
        )
        .await
        .map_err(|step| step.failure(limits))?;
        if text(&found, 0).as_deref() != Some("InnoDB") {
            return Err(limits.or(Fail::Failed));
        }
        verify_table(limits, &mut p.conn, destination, table).await?;
        let found =
            row(limits, &mut p.conn, &format!("SELECT COUNT(*) FROM {database}.{}", quote(&table.name)), &[]).await.map_err(|step| step.failure(limits))?;
        if integer(&found, 0) != Some(table.rows as i64) {
            return Err(limits.or(Fail::Failed));
        }
    }
    Ok(())
}

/// `configureMySQLRestore`: fixed session settings, whatever the archive said.
async fn configure(limits: &Limits, conn: &mut Conn, flavor: &str) -> Result<(), Fail> {
    let mode = format!("SET SESSION sql_mode='{RESTORE_MODE}'");
    let mut statements = vec![
        "SET NAMES utf8mb4",
        "SET SESSION time_zone='+00:00'",
        mode.as_str(),
        "SET SESSION foreign_key_checks=1,unique_checks=1,sql_notes=1",
        "SET SESSION lock_wait_timeout=5,innodb_lock_wait_timeout=5",
    ];
    if flavor == "mariadb" {
        statements.push("SET SESSION check_constraint_checks=1");
    }
    for statement in statements {
        if !matches!(exec(limits, conn, statement).await, Ok(Ok(()))) {
            return Err(limits.or(Fail::Failed));
        }
    }
    Ok(())
}

/// `restoreMySQLBackup` after the review matched: create the database, its tables, the rows in one transaction and
/// the foreign keys, then check the result.
async fn apply(limits: &Limits, maintenance: &Source, p: &mut Prepared, review: &Review, outcome: &Cell<Outcome>) -> Result<i64, Fail> {
    let flavor = p.flavor.clone();
    configure(limits, &mut p.conn, &flavor).await?;
    authorize(maintenance, &review.destination, &review.environment)?;
    limits.check()?;
    let database = quote(&review.destination);
    // A plain CREATE refuses an occupied destination, even one the catalog hid or another process just created.
    match exec(limits, &mut p.conn, &format!("CREATE DATABASE {database} DEFAULT CHARACTER SET utf8mb4 COLLATE {}", p.collation)).await {
        Ok(Ok(())) => {}
        Ok(Err(Error::Server { number: 1007, .. })) => return Err(Fail::Occupied),
        Ok(Err(Error::Server { number: 1044 | 1142 | 1227, .. })) => return Err(Fail::Permissions),
        Ok(Err(_)) => {
            outcome.set(Outcome::Unknown);
            return Err(limits.or(Fail::Failed));
        }
        Err(reason) => {
            outcome.set(Outcome::Unknown);
            return Err(reason);
        }
    }
    outcome.set(Outcome::CreatedUnrestored);
    let found = row(
        limits,
        &mut p.conn,
        "SELECT SCHEMA_NAME,DEFAULT_CHARACTER_SET_NAME,DEFAULT_COLLATION_NAME,
		(SELECT COUNT(*) FROM INFORMATION_SCHEMA.TABLES WHERE BINARY TABLE_SCHEMA=BINARY ?)
		FROM INFORMATION_SCHEMA.SCHEMATA WHERE BINARY SCHEMA_NAME=BINARY ?",
        &[&review.destination, &review.destination],
    )
    .await
    .map_err(|step| step.failure(limits))?;
    let empty = text(&found, 0).as_ref() == Some(&review.destination)
        && text(&found, 1).as_deref() == Some("utf8mb4")
        && text(&found, 2).as_ref() == Some(&p.collation)
        && integer(&found, 3) == Some(0);
    if !empty {
        return Err(limits.or(Fail::Failed));
    }
    for index in 0..p.plan.tables.len() {
        authorize(maintenance, &review.destination, &review.environment)?;
        let table = &p.plan.tables[index];
        let statement = format!("CREATE TABLE {database}.{} {}", quote(&table.name), table.declaration);
        exec_ddl(limits, &mut p.conn, &statement, outcome).await?;
    }
    apply_data(limits, p, maintenance, review, &database, outcome).await?;
    // Foreign keys go on after every row exists, with checks on, so the server validates each row.
    for index in 0..p.plan.tables.len() {
        for key in 0..p.plan.tables[index].foreign_keys.len() {
            authorize(maintenance, &review.destination, &review.environment)?;
            let table = &p.plan.tables[index];
            let foreign = &table.foreign_keys[key];
            let statement =
                format!("ALTER TABLE {database}.{} ADD {}{database}.{}{}", quote(&table.name), foreign.before, quote(&foreign.parent), foreign.after);
            exec_ddl(limits, &mut p.conn, &statement, outcome).await?;
        }
    }
    outcome.set(Outcome::Unknown);
    verify_target(limits, p, &review.destination, &database).await?;
    outcome.set(Outcome::Restored);
    Ok(p.plan.tables.len() as i64)
}

/// `reviewMySQLRestore` and `restoreMySQLBackup` for a decoded request.
pub(super) async fn restore(
    limits: &Limits,
    maintenance: &Source,
    input: &mut tokio::io::Stdin,
    destination: &str,
    environment: &str,
    reviewed: Option<&Review>,
    outcome: &Cell<Outcome>,
) -> Result<Restored, Fail> {
    if reviewed.is_some_and(|review| maintenance.read_only || !crate::migration::valid_digest(&review.digest)) || reviewed.is_none() && !maintenance.read_only {
        return Err(Fail::RestoreInvalid);
    }
    let mut prepared = prepare(limits, maintenance, input, destination, environment).await?;
    let result = match reviewed {
        None => Ok(Restored::Review(prepared.review.clone())),
        Some(review) if *review != prepared.review => Err(Fail::ReviewChanged),
        Some(review) => apply(limits, maintenance, &mut prepared, review, outcome).await.map(Restored::Result),
    };
    let Prepared { conn, .. } = prepared;
    let _ = tokio::time::timeout(Duration::from_secs(1), conn.close()).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_split_as_in_go() {
        assert_eq!(split(b"  SELECT 1; x", false), Ok((11, Some(&b"SELECT 1"[..]))));
        assert_eq!(split(b"INSERT 'a;b'", false), Ok((0, None)));
        assert_eq!(split(b"INSERT 'a;b';", false), Ok((13, Some(&b"INSERT 'a;b'"[..]))));
        assert_eq!(split(b"'unterminated", true), Err(()));
        assert_eq!(split(b"/*!40101 SET NAMES utf8mb4 */;", false), Ok((29, Some(&b"/*!40101 SET NAMES utf8mb4 */"[..]))));
        assert_eq!(split(b"-- note\nX;", false), Ok((8, Some(&b"-- note"[..]))));
        assert_eq!(split(b"# end", true), Ok((5, Some(&b"# end"[..]))));
    }

    #[test]
    fn comments_and_session_lines_follow_go() {
        assert!(comment_allowed(b"/*!40101 SET NAMES utf8mb4 */"));
        assert!(comment_allowed(b"/*!40101 SET @saved_cs_client     = @@character_set_client */"));
        assert!(!comment_allowed(b"/*!40101 DROP TABLE x */"));
        assert!(comment_allowed(br"/*M!999999\- enable the sandbox mode */"));
        assert!(!comment_allowed(b"/*m!100000 anything */"));
        assert!(comment_allowed(b"/* plain */"));
        assert!(session_line("set   names utf8mb4"));
    }

    #[test]
    fn numbers_follow_the_go_pattern() {
        for valid in ["1", "-1", "+1.5", "1.", ".5", "1e5", "1.5E-3"] {
            assert!(valid_number(valid.as_bytes()), "{valid}");
        }
        for invalid in [".", "e5", "1e", "1-", "--1", "1.2.3"] {
            assert!(!valid_number(invalid.as_bytes()), "{invalid}");
        }
    }

    #[test]
    fn definitions_and_inserts_parse_as_in_go() {
        let ddl = "CREATE TABLE `t` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  `p` int DEFAULT NULL,\n  `n` varchar(10) COLLATE utf8mb4_bin DEFAULT 'x',\n  PRIMARY KEY (`id`),\n  KEY `p` (`p`),\n  CONSTRAINT `fk` FOREIGN KEY (`p`) REFERENCES `t` (`id`) ON DELETE CASCADE,\n  CONSTRAINT `c` CHECK ((`id` > 0))\n) ENGINE=InnoDB AUTO_INCREMENT=3 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci";
        let mut parser = Parser::new(ddl);
        assert!(parser.word("CREATE"));
        let table = parse_ddl(&mut parser).unwrap();
        assert_eq!(table.fields, ["id", "p", "n"]);
        assert_eq!(table.indexes.len(), 2);
        assert_eq!(table.checks, 1);
        assert_eq!(table.named_checks, ["c"]);
        assert_eq!(table.foreign_keys[0].before, "CONSTRAINT `fk` FOREIGN KEY (`p`) REFERENCES ");
        assert_eq!(table.foreign_keys[0].after, " (`id`) ON DELETE CASCADE");
        assert!(table.declaration.starts_with("(`id` int NOT NULL AUTO_INCREMENT, `p` int DEFAULT NULL,"));
        assert!(table.declaration.ends_with(") ENGINE=InnoDB AUTO_INCREMENT=3 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci"));
        let plan = Plan { by_name: [("t".to_owned(), 0)].into(), tables: vec![table] };
        let mut parser = Parser::new("INSERT INTO `t` VALUES (1,NULL,'a'),(2,1,0x)");
        assert!(parser.word("INSERT"));
        assert_eq!(
            parse_insert(&mut parser, &plan).map(|(index, tail, rows)| (index, tail.to_owned(), rows)),
            Some((0, " VALUES (1,NULL,'a'),(2,1,0x)".into(), 2))
        );
        let mut parser = Parser::new("INSERT INTO `t` VALUES (1,NULL)");
        parser.word("INSERT");
        assert!(parse_insert(&mut parser, &plan).is_none());
    }

    #[test]
    fn grants_are_checked_as_in_go() {
        let account = "restorer@%";
        let grants = |lines: &[&str]| lines.iter().map(|line| (*line).to_owned()).collect::<Vec<_>>();
        let exact = grants(&[
            "GRANT USAGE ON *.* TO `restorer`@`%` REQUIRE SSL",
            "GRANT SELECT ON `maint`.* TO `restorer`@`%`",
            "GRANT SELECT, INSERT, CREATE, REFERENCES, ALTER ON `dest`.* TO `restorer`@`%`",
        ]);
        assert!(grants_allowed(&exact, account, "maint", "dest"));
        let mut wider = exact.clone();
        wider[2] = "GRANT SELECT, INSERT, CREATE, REFERENCES, ALTER, DROP ON `dest`.* TO `restorer`@`%`".into();
        assert!(!grants_allowed(&wider, account, "maint", "dest"));
        let mariadb = grants(&[
            "GRANT USAGE ON *.* TO `restorer`@`%` IDENTIFIED BY PASSWORD '*AB'",
            "GRANT SELECT ON `maint`.* TO `restorer`@`%`",
            "GRANT SELECT, INSERT, CREATE, REFERENCES, ALTER ON `dest`.* TO `restorer`@`%`",
        ]);
        assert!(grants_allowed(&mariadb, account, "maint", "dest"));
        assert!(!grants_allowed(&exact[..2], account, "maint", "dest"));
    }

    /// Pinned while the Go build still matched it byte for byte in the live tests.
    #[test]
    fn the_review_digest_is_pinned() {
        let maintenance: Source = serde_json::from_value(serde_json::json!({
            "engine": "mysql", "host": "db.example.com", "port": 3307, "database": "mysql", "user": "maintainer",
            "password": "secret", "ca_certificate_pem": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
            "client_certificate_pem": "-----BEGIN CERTIFICATE-----\nMIID\n-----END CERTIFICATE-----\n",
            "mysql_session_time_zone": "+03:00",
        }))
        .unwrap();
        let target = Target {
            Flavor: "mysql".into(),
            Version: "8.4.3".into(),
            Account: "maintainer@%".into(),
            CaseMode: 0,
            Hostname: "db-ö1".into(),
            ServerID: 7,
            InstanceID: "3e11fa47-71ca-11e1-9e33-c80aa9429562".into(),
        };
        let review: Review = serde_json::from_value(serde_json::json!({
            "destination": "restored", "environment": "production", "bytes": 4096, "objects": 12,
        }))
        .unwrap();
        assert_eq!(restore_digest(&maintenance, &target, &[7; 32], &review), "eb124fd86ceb78d29e20e0c4ff8b9bc849dc72a6aefe3e8893cba733a746d2a0");
    }
}
