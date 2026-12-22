//! MongoDB, read-only, through the official `mongodb` crate over verified TLS.
//!
//! MongoDB is not relational, so its data is fitted to the app's model as `docs/design/2026-12-22-mongodb.md`
//! describes:
//!
//! - A database is an object's schema; `local` and `config` hold the server's own data and are not listed.
//! - A collection, view or time series collection is an object; `system.*` collections are not listed.
//! - A page of documents is a grid: its columns are the top-level fields of that page (`_id` first, then in the order
//!   they first appear), each cell the field's value as relaxed Extended JSON (`mongo_bson.rs`), and an absent field a
//!   null cell. A collection opened without a sort is paged by `_id` (a keyset cursor); a sorted page, a view and a
//!   time series collection by skipping, up to [`MAX_SKIP`] documents.
//! - The grid's search box holds a filter document in Extended JSON; the console runs one read (`mongo_console.rs`).
//!
//! The profile's database is the authentication database (`authSource`) and the console's database. The connection is
//! always TLS, verified with the profile's CA or the system's trust store, straight to one server
//! (`directConnection`), with `readConcern: local` on every read and the primary as read preference.
//!
//! Nothing but the driver's own commands and the console's allowlist keep it read-only: every command sent is a read
//! the driver built from checked parts, and no write is ever built.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ::mongodb::bson::{Bson, Document, doc};
use ::mongodb::options::{ClientOptions, Credential, ReadPreference, SelectionCriteria, ServerAddress, Tls, TlsOptions};
use base64::Engine as _;
use serde::Serialize;

use crate::browse::{self, Browse, Cursor, Object, ObjectSearch, TimeOrder};
use crate::export::{self, Format, Frames, Rows};
use crate::issue::Issue;
use crate::mongo_bson::{self as extjson, Layout, Mode};
use crate::mongo_console::{self as console, Command, Refusal};
use crate::postgres::{DEFAULT_OPERATION_TIMEOUT, Grid, Limits};
use crate::source::{Source, valid_server_host};
use crate::structure::{IndexPart, Structure, StructureColumn, Text};
use crate::values::{self, Value};

/// The deepest a sorted page or a view's page may skip: the server reads and drops every skipped document.
pub(crate) const MAX_SKIP: u64 = 10_000;
/// The longest filter document the grid's search box may hold.
const FILTER_BYTES: usize = 16 * 1024;
/// The longest keyset cursor (an `_id` as canonical Extended JSON).
const CURSOR_BYTES: usize = 2048;
/// How much of a value a grid cell renders before the cell preview cuts it (192 bytes).
const CELL_RENDER: usize = 256;
/// The documents a structure samples with `$sample`.
const SAMPLE_SIZE: i64 = 100;
/// The documents an export's CSV header is taken from: a later document with another top-level field fails the export
/// (JSON Lines has no header and keeps every field).
const CSV_HEADER_DOCUMENTS: usize = 1000;
/// The bytes of those documents held at once.
const CSV_HEADER_BYTES: usize = 64 << 20;
/// Documents per batch of an export.
const EXPORT_BATCH: i64 = 1000;
/// The time a request leaves the server to answer an error before the driver's own budget ends.
const SERVER_MARGIN: Duration = Duration::from_millis(750);
/// The TCP connect and server selection limits of the crate, below every operation budget.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The oldest wire version accepted: MongoDB 7.0's.
const MIN_WIRE_VERSION: i64 = 21;

/// Whether the connection is one this driver reads MongoDB over: read-only, verified TLS straight to one server, a
/// password login. SSH routes and client certificates (X.509 login) were not verified against MongoDB.
pub(crate) fn valid_source(source: &Source) -> bool {
    source.engine == "mongodb" && source.read_only && source.direct_tls() && !source.uses_ssh() && !source.has_client_identity()
}

/// What a listed namespace is, as an object's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Collection,
    View,
    TimeSeries,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Collection, Self::View, Self::TimeSeries];

    fn name(self) -> &'static str {
        match self {
            Self::Collection => "collection",
            Self::View => "view",
            Self::TimeSeries => "time series",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }

    /// What `listCollections` answers as `type`.
    fn server_type(self) -> &'static str {
        match self {
            Self::Collection => "collection",
            Self::View => "view",
            Self::TimeSeries => "timeseries",
        }
    }

    fn from_server(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.server_type() == name)
    }
}

/// Whether a server release is one the driver was built for: 7.0.x or any 8.x. Only 8.x was run live.
fn supported(version: &str) -> bool {
    let mut parts = version.split('.');
    let mut number = || parts.next().filter(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))?.parse::<u64>().ok();
    let (Some(major), Some(minor), Some(_patch)) = (number(), number(), number()) else { return false };
    parts.next().is_none() && (major == 8 || major == 7 && minor == 0)
}

/// The issue for an error of the crate, by its kind and the server's numeric code only: the server's text can name
/// users, databases and grants, and never leaves the driver.
fn issue_for(error: &::mongodb::error::Error) -> Issue {
    use ::mongodb::error::ErrorKind;
    match error.kind.as_ref() {
        ErrorKind::Authentication { .. } => Issue::AuthenticationFailed,
        ErrorKind::Command(command) => issue_for_code(command.code),
        // The server could not be reached or chosen within the selection limit.
        ErrorKind::ServerSelection { .. } | ErrorKind::ConnectionPoolCleared { .. } | ErrorKind::DnsResolve { .. } | ErrorKind::Shutdown => {
            Issue::ConnectionFailed
        }
        ErrorKind::Io(io) if io.get_ref().is_some_and(|inner| inner.is::<rustls::Error>()) => Issue::TlsFailed,
        ErrorKind::Io(io) if io.kind() == std::io::ErrorKind::TimedOut => Issue::Timeout,
        ErrorKind::Io(_) => Issue::ConnectionFailed,
        ErrorKind::InvalidTlsConfig { .. } => Issue::TlsFailed,
        ErrorKind::IncompatibleServer { .. } => Issue::UnsupportedMongoDbServer,
        _ => Issue::Failed,
    }
}

/// The issue for a server error code (`src/mongo/base/error_codes.yml`).
fn issue_for_code(code: i32) -> Issue {
    match code {
        // AuthenticationFailed.
        18 => Issue::AuthenticationFailed,
        // Unauthorized.
        13 => Issue::PermissionDenied,
        // MaxTimeMSExpired, and NetworkInterfaceExceededTimeLimit.
        50 | 202 => Issue::Timeout,
        // NotWritablePrimary, NotPrimaryNoSecondaryOk, NotPrimaryOrSecondary, InterruptedDueToReplStateChange,
        // PrimarySteppedDown, ShutdownInProgress, InterruptedAtShutdown, HostUnreachable, HostNotFound,
        // NetworkTimeout: the server cannot serve the read now.
        10107 | 13435 | 13436 | 11602 | 189 | 91 | 11600 | 6 | 7 | 89 => Issue::ConnectionFailed,
        // BadValue, FailedToParse, TypeMismatch, InvalidOptions, Location codes for unknown operators and stages,
        // InvalidPipelineOperator, InvalidNamespace: the command as written cannot run.
        2 | 9 | 14 | 72 | 73 | 168 | 15952 | 16410 | 16436 | 17276 | 31249 | 31325 | 40323 | 40324 | 40352 | 40414 | 40415 | 51024 => Issue::SyntaxError,
        // NamespaceNotFound (26), CommandNotFound (59) and the rest.
        _ => Issue::Failed,
    }
}

/// A CA bundle written to a private file for the crate, which reads trust anchors only from a path; removed on drop.
/// The bundle is the profile's, checked with the same rules as every other engine's (`tls::ca_certificates`), or the
/// system's trust store, so that a profile without a CA trusts what the other engines trust rather than the crate's
/// built-in Mozilla list.
struct CaFile(std::path::PathBuf);

impl CaFile {
    fn write(certificates: &[rustls::pki_types::CertificateDer<'_>]) -> Result<Self, Issue> {
        use std::io::Write as _;
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let mut pem = String::new();
        for certificate in certificates {
            let encoded = base64::engine::general_purpose::STANDARD.encode(certificate.as_ref());
            pem.push_str("-----BEGIN CERTIFICATE-----\n");
            for line in encoded.as_bytes().chunks(64) {
                pem.push_str(std::str::from_utf8(line).map_err(|_| Issue::TlsFailed)?);
                pem.push('\n');
            }
            pem.push_str("-----END CERTIFICATE-----\n");
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos());
        let name = format!("dataflect-mongodb-ca-{}-{nanos}-{}.pem", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut handle = options.open(&path).map_err(|_| Issue::TlsFailed)?;
        // From here the file is removed when `file` drops, also when the write fails.
        let file = Self(path);
        handle.write_all(pem.as_bytes()).map_err(|_| Issue::TlsFailed)?;
        Ok(file)
    }
}

impl Drop for CaFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The checked settings of a connection and the budget of one operation.
struct Client<'a> {
    source: &'a Source,
    config: std::sync::Arc<rustls::ClientConfig>,
    name: rustls::pki_types::ServerName<'static>,
    certificates: Vec<rustls::pki_types::CertificateDer<'static>>,
    deadline: tokio::time::Instant,
}

impl<'a> Client<'a> {
    /// Check the settings before any traffic: one server, a login with its authentication database, verified TLS.
    fn new(source: &'a Source, budget: Duration) -> Result<Self, Issue> {
        if !valid_source(source) || !source.complete() || !valid_server_host(&source.host) || !console::valid_database(&source.database) {
            return Err(Issue::Failed);
        }
        let config = crate::tls::client_config(source.ca_bundle(), None).map_err(|_| Issue::TlsFailed)?;
        let name = crate::tls::server_name(&source.host).map_err(|_| Issue::TlsFailed)?;
        let certificates = match source.ca_bundle() {
            Some(bundle) => crate::tls::ca_certificates(bundle).map_err(|_| Issue::TlsFailed)?,
            None => {
                let system = rustls_native_certs::load_native_certs().certs;
                if system.is_empty() {
                    return Err(Issue::TlsFailed);
                }
                system
            }
        };
        Ok(Self { source, config, name, certificates, deadline: tokio::time::Instant::now() + budget })
    }

    /// Connect: a TLS handshake of the driver's own first, so a certificate or name failure is told apart from an
    /// unreachable server (the crate reports both as a failed server selection), then the crate's client, then the
    /// server's identity and release.
    async fn connect(&self) -> Result<Session, Issue> {
        let source = self.source;
        let connect_deadline = self.deadline.min(tokio::time::Instant::now() + CONNECT_TIMEOUT);
        let tcp = tokio::time::timeout_at(connect_deadline, tokio::net::TcpStream::connect((source.host.as_str(), source.port)))
            .await
            .map_err(|_| Issue::ConnectionFailed)?
            .map_err(|_| Issue::ConnectionFailed)?;
        let connector = tokio_rustls::TlsConnector::from(self.config.clone());
        let tls = tokio::time::timeout_at(self.deadline, connector.connect(self.name.clone(), tcp))
            .await
            .map_err(|_| Issue::Timeout)?
            .map_err(|error| if error.get_ref().is_some_and(|inner| inner.is::<rustls::Error>()) { Issue::TlsFailed } else { Issue::ConnectionFailed })?;
        drop(tls);
        let ca = CaFile::write(&self.certificates)?;
        let credential = Credential::builder().username(source.user.clone()).password(source.password.clone()).source(source.database.clone()).build();
        let options = ClientOptions::builder()
            .hosts(vec![ServerAddress::Tcp { host: source.host.clone(), port: Some(source.port) }])
            .app_name("Dataflect".to_owned())
            .direct_connection(true)
            .tls(Tls::Enabled(TlsOptions::builder().ca_file_path(ca.0.clone()).build()))
            .credential(credential)
            .connect_timeout(CONNECT_TIMEOUT)
            .server_selection_timeout(CONNECT_TIMEOUT)
            .selection_criteria(SelectionCriteria::ReadPreference(ReadPreference::Primary))
            .retry_reads(false)
            .retry_writes(false)
            .max_pool_size(2)
            .build();
        let client = ::mongodb::Client::with_options(options).map_err(|error| issue_for(&error))?;
        // The crate read the bundle into its TLS settings when the client was made.
        drop(ca);
        let session = Session { client, deadline: self.deadline, database: source.database.clone() };
        session.check_server().await?;
        Ok(session)
    }
}

/// The identity a `buildInfo` reply must show, and the release it must name.
fn check_build(hello: &Document, build: &Document) -> Result<(), Issue> {
    let integer = |document: &Document, key: &str| match document.get(key) {
        Some(Bson::Int32(value)) => Some(i64::from(*value)),
        Some(Bson::Int64(value)) => Some(*value),
        Some(Bson::Double(value)) if value.fract() == 0.0 => Some(*value as i64),
        _ => None,
    };
    // A router (mongos) and an arbiter were not verified; an arbiter holds no data.
    if hello.get_str("msg").ok() == Some("isdbgrid") || hello.get_bool("arbiterOnly").ok() == Some(true) {
        return Err(Issue::UnsupportedMongoDbServer);
    }
    let Some(wire) = integer(hello, "maxWireVersion") else { return Err(Issue::NotMongoDb) };
    let (Ok(version), Ok(git)) = (build.get_str("version"), build.get_str("gitVersion")) else { return Err(Issue::NotMongoDb) };
    // MongoDB's own builds name their commit; FerretDB and others that speak the protocol add their own fields.
    if git.len() != 40 || !git.bytes().all(|byte| byte.is_ascii_hexdigit()) || build.contains_key("ferretdb") || build.contains_key("ferretdbVersion") {
        return Err(Issue::NotMongoDb);
    }
    if !supported(version) || wire < MIN_WIRE_VERSION {
        return Err(Issue::UnsupportedMongoDbServer);
    }
    Ok(())
}

/// A connected client and the operation's deadline.
struct Session {
    client: ::mongodb::Client,
    deadline: tokio::time::Instant,
    /// The profile's database: the authentication database and the console's.
    database: String,
}

impl Session {
    /// What the server may spend on one command: the rest of the budget, less time to answer.
    fn max_time_ms(&self) -> i64 {
        let left = self.deadline.saturating_duration_since(tokio::time::Instant::now()).saturating_sub(SERVER_MARGIN);
        i64::try_from(left.as_millis()).unwrap_or(i64::MAX).max(1)
    }

    fn primary() -> SelectionCriteria {
        SelectionCriteria::ReadPreference(ReadPreference::Primary)
    }

    async fn command(&self, database: &str, command: Document) -> Result<Document, Issue> {
        self.client.database(database).run_command(command).selection_criteria(Self::primary()).await.map_err(|error| issue_for(&error))
    }

    /// A cursor command's first `limit` documents, and whether there were more. The cursor is killed on drop.
    async fn documents(&self, database: &str, command: Document, limit: usize) -> Result<(Vec<Document>, bool), Issue> {
        let mut cursor = self.cursor(database, command).await?;
        let mut documents = Vec::new();
        while cursor.advance().await.map_err(|error| issue_for(&error))? {
            if documents.len() == limit {
                return Ok((documents, true));
            }
            documents.push(cursor.deserialize_current().map_err(|_| Issue::Failed)?);
        }
        Ok((documents, false))
    }

    /// A cursor over a command's documents. The command carries its own `maxTimeMS`, which the server counts across
    /// every `getMore` of a find or aggregate; the crate's `max_time` option would be sent on each `getMore`, which the
    /// server refuses for a cursor that does not wait for data.
    async fn cursor(&self, database: &str, command: Document) -> Result<::mongodb::Cursor<Document>, Issue> {
        self.client.database(database).run_cursor_command(command).selection_criteria(Self::primary()).await.map_err(|error| issue_for(&error))
    }

    /// The server must be MongoDB itself, a release the driver reads, and not a router or an arbiter.
    async fn check_server(&self) -> Result<(), Issue> {
        let hello = self.command("admin", doc! {"hello": 1}).await?;
        let build = self.command("admin", doc! {"buildInfo": 1}).await?;
        check_build(&hello, &build)
    }

    /// The databases to list: those the login may read (`authorizedDatabases`), without the server's own `local` and
    /// `config`, sorted. A login that may not list them sees its own database.
    async fn databases(&self) -> Result<Vec<String>, Issue> {
        let reply = match self.command("admin", doc! {"listDatabases": 1, "nameOnly": true, "authorizedDatabases": true}).await {
            Err(Issue::PermissionDenied) => return Ok(vec![self.database.clone()]),
            reply => reply?,
        };
        let mut names = Vec::new();
        for entry in reply.get_array("databases").map_err(|_| Issue::Failed)? {
            let name = entry.as_document().and_then(|entry| entry.get_str("name").ok()).ok_or(Issue::Failed)?;
            if !matches!(name, "local" | "config") && console::valid_database(name) {
                names.push(name.to_owned());
            }
        }
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// The collections, views and time series collections of `database` that `filter` matches, without `system.*`;
    /// `None` when the login may not list them. Unknown types are left out and say the list is not whole.
    async fn collections(&self, database: &str, filter: Document, limit: usize) -> Result<Option<(Vec<(String, Kind)>, bool)>, Issue> {
        let filter = doc! {"$and": [{"name": {"$not": {"$regex": "^system\\."}}}, filter]};
        let command = doc! {"listCollections": 1, "nameOnly": true, "authorizedCollections": true, "filter": filter, "cursor": {"batchSize": 1000}};
        let (entries, mut more) = match self.documents(database, command, limit).await {
            Err(Issue::PermissionDenied) => return Ok(None),
            entries => entries?,
        };
        let mut found = Vec::new();
        for entry in entries {
            let (Ok(name), Ok(kind)) = (entry.get_str("name"), entry.get_str("type")) else { return Err(Issue::Failed) };
            match Kind::from_server(kind) {
                Some(kind) if console::valid_collection(name) && name.len() <= 512 => found.push((name.to_owned(), kind)),
                _ => more = true,
            }
        }
        Ok(Some((found, more)))
    }
}

/// Run `work` on a connected session for `source`, within the budget and stopped by SIGTERM or the cancellation event.
async fn with_session<T>(source: &Source, budget: Duration, work: impl AsyncFnOnce(&Session) -> Result<T, Issue>) -> Result<T, Issue> {
    let client = Client::new(source, budget)?;
    let mut limits = Limits::new(client.deadline.into_std(), true);
    limits
        .run(async {
            let session = client.connect().await?;
            work(&session).await
        })
        .await
}

/// `verify-profile`: MongoDB 7.0 or 8.x answers over verified TLS with this login and authentication database.
pub async fn verify_profile(source: &Source) -> Result<(), Issue> {
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |_| Ok(())).await
}

/// Up to `limit` objects matching `filter` in every listed database, sorted by database and name, and whether the list
/// is not whole: the limit was reached, or a database could not be listed.
async fn collect(session: &Session, filter: Document, limit: usize) -> Result<(Vec<Object>, bool), Issue> {
    let mut found: Vec<Object> = Vec::new();
    let mut more = false;
    for database in session.databases().await? {
        let Some((collections, partial)) = session.collections(&database, filter.clone(), limit + 1).await? else {
            more = true;
            continue;
        };
        more |= partial;
        found.extend(collections.into_iter().map(|(name, kind)| Object { schema: database.clone(), name, kind: kind.name().to_owned() }));
        if found.len() > limit {
            more = true;
            break;
        }
    }
    found.sort_by(|left, right| (&left.schema, &left.name).cmp(&(&right.schema, &right.name)));
    if found.len() > limit {
        found.truncate(limit);
        more = true;
    }
    Ok((found, more))
}

/// `objects`: up to [`browse::OBJECT_LIMIT`] collections and views of every listed database.
pub async fn list_objects(source: &Source) -> Result<(Vec<Object>, bool), Issue> {
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| collect(session, Document::new(), browse::OBJECT_LIMIT).await).await
}

/// The user's search text as a regular expression that matches it literally anywhere.
fn search_pattern(text: &str) -> String {
    let mut pattern = String::with_capacity(text.len());
    for char in text.chars() {
        if "\\^$.|?*+()[]{}/".contains(char) {
            pattern.push('\\');
        }
        pattern.push(char);
    }
    pattern
}

/// `search-objects`: up to [`browse::SEARCH_PAGE`] collections and views whose name contains the text, without
/// regard to case, in every listed database. The app sends neither a schema nor a cursor.
pub async fn search_objects(source: &Source, search: &ObjectSearch) -> Result<(Vec<Object>, bool), Issue> {
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    if search.query.is_empty() || search.query.len() > 1024 || search.query.contains('\0') || search.schema.is_some() || search.after.is_some() {
        return Err(Issue::Failed);
    }
    let filter = doc! {"name": {"$regex": search_pattern(&search.query), "$options": "i"}};
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| collect(session, filter, browse::SEARCH_PAGE).await).await
}

/// `lookup-object`: the collection or view with exactly this database and name.
pub async fn lookup_object(source: &Source, object: &Object) -> Result<Vec<Object>, Issue> {
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    if !object.kind.is_empty() || !console::valid_database(&object.schema) || !console::valid_collection(&object.name) {
        return Err(Issue::Failed);
    }
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let found = session.collections(&object.schema, doc! {"name": &object.name}, 2).await?.ok_or(Issue::PermissionDenied)?;
        Ok(found
            .0
            .into_iter()
            .filter(|(name, _)| *name == object.name)
            .map(|(name, kind)| Object { schema: object.schema.clone(), name, kind: kind.name().to_owned() })
            .collect())
    })
    .await
}

/// The checks every operation on one object makes before connecting.
fn checked_object(object: &Object) -> Result<Kind, Issue> {
    let kind = Kind::from_name(&object.kind).ok_or(Issue::Failed)?;
    if !console::valid_database(&object.schema) || !console::valid_collection(&object.name) || object.name.starts_with("system.") {
        return Err(Issue::Failed);
    }
    Ok(kind)
}

/// A grid page's settings: the filter document typed into the search box, the column sorts, the page and the keyset
/// cursor. Column filters (`contains`) have no MongoDB meaning and are refused.
#[derive(Debug, Default, PartialEq)]
struct Paging {
    filter: Document,
    sorts: Vec<(String, bool)>,
    page: u64,
    after: Option<Bson>,
}

/// A top-level field the grid may sort by: not empty, no path (`.`) and no operator (`$`).
fn sortable(field: &str) -> bool {
    !field.is_empty() && field.len() <= 512 && !field.contains(['.', '\0']) && !field.starts_with('$')
}

fn paging(browse: Option<&Browse>) -> Result<Paging, Issue> {
    let Some(browse) = browse else { return Ok(Paging::default()) };
    let page = u64::try_from(browse.page).ok().filter(|page| *page <= browse::MAX_PAGE).ok_or(Issue::Failed)?;
    if !browse.filters.is_empty() || browse.sorts.len() > browse::SORT_LIMIT {
        return Err(Issue::Failed);
    }
    let mut sorts: Vec<(String, bool)> = Vec::new();
    for sort in &browse.sorts {
        if !sortable(&sort.column) || sorts.iter().any(|(column, _)| *column == sort.column) {
            return Err(Issue::Failed);
        }
        sorts.push((sort.column.clone(), sort.descending));
    }
    let filter = if browse.search.trim().is_empty() {
        Document::new()
    } else {
        if browse.search.len() > FILTER_BYTES || browse.search.contains('\0') {
            return Err(Issue::Failed);
        }
        let filter = extjson::parse_document(&browse.search).map_err(|_| Issue::SyntaxError)?;
        console::scan_document(&filter).map_err(|refusal| refusal_issue(refusal))?;
        filter
    };
    let after = match &browse.after {
        None => None,
        Some(Cursor { time, skip }) => {
            if !sorts.is_empty() || *skip != 0 || page == 0 || time.is_empty() || time.len() > CURSOR_BYTES {
                return Err(Issue::Failed);
            }
            Some(extjson::parse_value(time).map_err(|_| Issue::Failed)?)
        }
    };
    Ok(Paging { filter, sorts, page, after })
}

fn refusal_issue(refusal: Refusal) -> Issue {
    match refusal {
        Refusal::Syntax => Issue::SyntaxError,
        Refusal::NotAllowed => Issue::MongoDbCommandRefused,
    }
}

/// The `$type` aliases of each bracket of BSON's comparison order, lowest first. `{_id: {$gt: v}}` compares only
/// within `v`'s bracket, so the keyset filter adds every later bracket explicitly.
const TYPE_ORDER: [&[&str]; 13] = [
    &["minKey"],
    &["null", "undefined"],
    &["int", "long", "double", "decimal"],
    &["string", "symbol"],
    &["object"],
    &["array"],
    &["binData"],
    &["objectId"],
    &["bool"],
    &["date"],
    &["timestamp"],
    &["regex"],
    &["maxKey"],
];

/// The documents after `last` in ascending `_id` order, across every BSON type; `None` for an `_id` of a type outside
/// the order (JavaScript, a DBPointer), which then pages by skipping.
fn after_filter(last: &Bson) -> Option<Document> {
    let name = extjson::type_name(last);
    let bracket = TYPE_ORDER.iter().position(|bracket| bracket.contains(&name))?;
    let later: Vec<Bson> = TYPE_ORDER[bracket + 1..].iter().flat_map(|bracket| bracket.iter().map(|alias| Bson::String((*alias).to_owned()))).collect();
    let mut branches = vec![Bson::Document(doc! {"_id": {"$gt": last.clone()}})];
    if !later.is_empty() {
        branches.push(Bson::Document(doc! {"_id": {"$type": later}}));
    }
    Some(doc! {"$or": branches})
}

/// The columns of a page of documents: `_id` first when any has one, then every other top-level field in the order
/// it first appears. A page without documents, or of empty documents, still shows `_id`: a grid has a column.
fn columns_of(documents: &[Document]) -> Vec<String> {
    let mut columns: Vec<String> = Vec::new();
    if documents.is_empty() || documents.iter().any(|document| document.contains_key("_id")) {
        columns.push("_id".into());
    }
    let mut seen: std::collections::HashSet<&str> = columns.iter().map(String::as_str).collect();
    let mut rest = Vec::new();
    for document in documents {
        for key in document.keys() {
            if seen.insert(key.as_str()) {
                rest.push(key.clone());
            }
        }
    }
    columns.extend(rest);
    if columns.is_empty() {
        columns.push("_id".into());
    }
    columns
}

/// A grid cell: an absent field is a null cell; a present one its value as relaxed Extended JSON (a string quoted, a
/// BSON null as `null`), cut to the cell preview.
fn cell(value: Option<&Bson>) -> Value {
    match value {
        None => Value { kind: "null", text: String::new() },
        Some(value) => {
            let mut text = String::new();
            extjson::write(value, Mode::Relaxed, Layout::Spaced, &mut text, CELL_RENDER);
            values::bounded_text(text.as_bytes())
        }
    }
}

/// A grid of documents with at most [`crate::postgres::COLUMN_LIMIT`] columns, the rest counted as hidden.
fn document_grid(documents: &[Document], more_rows: bool) -> Grid {
    let mut columns = columns_of(documents);
    let hidden_columns = columns.len().saturating_sub(crate::postgres::COLUMN_LIMIT);
    columns.truncate(crate::postgres::COLUMN_LIMIT);
    let rows = documents.iter().map(|document| columns.iter().map(|column| cell(document.get(column))).collect()).collect();
    Grid { columns, rows, more_rows, hidden_columns }
}

/// How a page of an object is read.
struct Plan {
    filter: Document,
    sort: Option<Document>,
    skip: u64,
    /// Whether the page is read by `_id` from a keyset cursor, so its reply carries the next one.
    keyset: bool,
}

fn plan(kind: Kind, paging: &Paging) -> Result<Plan, Issue> {
    let size = browse::PAGE_SIZE as u64;
    let user = paging.filter.clone();
    let with = |extra: Document| {
        if user.is_empty() {
            extra
        } else {
            doc! {"$and": [user.clone(), extra]}
        }
    };
    if !paging.sorts.is_empty() {
        let mut sort = Document::new();
        for (column, descending) in &paging.sorts {
            sort.insert(column.clone(), if *descending { -1 } else { 1 });
        }
        // `_id` breaks ties, so a sorted page is stable where `_id` is unique.
        if !sort.contains_key("_id") && kind == Kind::Collection {
            sort.insert("_id", 1);
        }
        let skip = paging.page.checked_mul(size).filter(|skip| *skip <= MAX_SKIP).ok_or(Issue::Failed)?;
        return Ok(Plan { filter: user, sort: Some(sort), skip, keyset: false });
    }
    if kind != Kind::Collection {
        // A view's `_id` may be absent, repeated or computed, and a time series collection has no `_id` index: their
        // pages follow the server's order.
        let skip = paging.page.checked_mul(size).filter(|skip| *skip <= MAX_SKIP).ok_or(Issue::Failed)?;
        return Ok(Plan { filter: user, sort: None, skip, keyset: false });
    }
    match paging.after.as_ref().map(after_filter) {
        Some(Some(after)) => Ok(Plan { filter: with(after), sort: Some(doc! {"_id": 1}), skip: 0, keyset: true }),
        Some(None) => Err(Issue::Failed),
        // A first page, or a later one the app has no cursor for: by `_id`, skipping.
        None => {
            let skip = paging.page.checked_mul(size).filter(|skip| *skip <= MAX_SKIP).ok_or(Issue::Failed)?;
            Ok(Plan { filter: user, sort: Some(doc! {"_id": 1}), skip, keyset: true })
        }
    }
}

fn find_command(object: &Object, plan: &Plan, limit: i64, batch: i64, max_time_ms: i64) -> Document {
    let mut command = doc! {"find": &object.name, "filter": plan.filter.clone()};
    if let Some(sort) = &plan.sort {
        command.insert("sort", sort.clone());
    }
    if plan.skip > 0 {
        command.insert("skip", plan.skip as i64);
    }
    if limit > 0 {
        command.insert("limit", limit);
    }
    command.insert("batchSize", batch);
    command.insert("maxTimeMS", max_time_ms);
    command.insert("readConcern", doc! {"level": "local"});
    command
}

/// `open-object`: one page of documents, and for a collection read by `_id`, where the next page starts.
pub async fn open_object(source: &Source, object: &Object, browse: Option<&Browse>) -> Result<(Grid, Option<TimeOrder>), Issue> {
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    let kind = checked_object(object)?;
    let paging = paging(browse)?;
    let plan = plan(kind, &paging)?;
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let size = browse::PAGE_SIZE;
        let command = find_command(object, &plan, size as i64 + 1, size as i64 + 1, session.max_time_ms());
        let (documents, more) = session.documents(&object.schema, command, size).await?;
        let grid = document_grid(&documents, more);
        let order = plan.keyset.then(|| {
            let next = more
                .then(|| documents.last().and_then(|document| document.get("_id")))
                .flatten()
                .map(extjson::cursor_text)
                .filter(|text| text.len() <= CURSOR_BYTES)
                .map(|time| Cursor { time, skip: 0 });
            TimeOrder { column: "_id".into(), next }
        });
        Ok((grid, order))
    })
    .await
}

/// MongoDB's own description of a collection or view, which has no place in the relational sections of a structure.
#[derive(Debug, Serialize)]
pub struct Details {
    /// What `listCollections` answers: `collection`, `view` or `timeseries`.
    #[serde(rename = "type")]
    collection_type: String,
    /// `count` without a query, from the collection's metadata; absent for views and time series collections, whose
    /// count runs their pipeline.
    #[serde(skip_serializing_if = "Option::is_none")]
    estimated_count: Option<i64>,
    /// The documents `$sample` read for the fields below.
    sampled: u32,
    fields: Vec<FieldStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capped: Option<Capped>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeseries: Option<TimeSeries>,
    /// A TTL collection's expiry.
    #[serde(skip_serializing_if = "Option::is_none")]
    expire_after_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    validator: Option<Text>,
    #[serde(skip_serializing_if = "Option::is_none")]
    validation_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    validation_action: Option<String>,
    /// A view's source collection and pipeline.
    #[serde(skip_serializing_if = "Option::is_none")]
    view_on: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pipeline: Option<Text>,
}

/// How often a top-level field appeared in the sample, and with which BSON types.
#[derive(Debug, Serialize, PartialEq)]
struct FieldStats {
    name: String,
    count: u32,
    types: Vec<TypeCount>,
}

#[derive(Debug, Serialize, PartialEq)]
struct TypeCount {
    #[serde(rename = "type")]
    name: String,
    count: u32,
}

#[derive(Debug, Serialize)]
struct Capped {
    size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    max: Option<i64>,
}

#[derive(Debug, Serialize)]
struct TimeSeries {
    time_field: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    meta_field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    granularity: Option<String>,
}

/// The fields of sampled documents: `_id` first, then in the order they first appear, each with its types by count.
/// A field named by the empty string or by more than 512 bytes is left out: no structure row can name it.
fn field_stats(documents: &[Document]) -> Vec<FieldStats> {
    columns_of(documents)
        .into_iter()
        .filter(|name| (1..=512).contains(&name.len()) && documents.iter().any(|document| document.contains_key(name)))
        .map(|name| {
            let mut types: Vec<TypeCount> = Vec::new();
            let mut count = 0;
            for value in documents.iter().filter_map(|document| document.get(&name)) {
                count += 1;
                let type_name = extjson::type_name(value);
                match types.iter_mut().find(|entry| entry.name == type_name) {
                    Some(entry) => entry.count += 1,
                    None => types.push(TypeCount { name: type_name.to_owned(), count: 1 }),
                }
            }
            types.sort_by(|left, right| right.count.cmp(&left.count).then_with(|| left.name.cmp(&right.name)));
            FieldStats { name, count, types }
        })
        .collect()
}

fn integer(value: Option<&Bson>) -> Option<i64> {
    match value? {
        Bson::Int32(value) => Some(i64::from(*value)),
        Bson::Int64(value) => Some(*value),
        Bson::Double(value) if value.fract() == 0.0 && value.is_finite() => Some(*value as i64),
        _ => None,
    }
}

fn json_text(value: &Bson) -> Text {
    crate::structure::clip(extjson::text(value, Mode::Relaxed, Layout::Pretty), crate::structure::TEXT_BYTES)
}

/// An index as the structure's index rows: one per key part, with what the index does in its details.
fn index_parts(index: &Document) -> Result<Vec<IndexPart>, Issue> {
    let name = index.get_str("name").map_err(|_| Issue::Failed)?;
    let key = index.get_document("key").map_err(|_| Issue::Failed)?;
    let unique = index.get_bool("unique").unwrap_or(false) || name == "_id_";
    let mut details = Vec::new();
    if index.get_bool("sparse").ok() == Some(true) {
        details.push("sparse".to_owned());
    }
    if let Some(seconds) = integer(index.get("expireAfterSeconds")) {
        details.push(format!("TTL {seconds} s"));
    }
    if index.get_bool("hidden").ok() == Some(true) {
        details.push("hidden".to_owned());
    }
    if let Ok(collation) = index.get_document("collation")
        && let Ok(locale) = collation.get_str("locale")
    {
        details.push(format!("collation {locale}"));
    }
    let predicate = index.get_document("partialFilterExpression").ok().map(|filter| json_text(&Bson::Document(filter.clone())));
    // The structure's index rows name a partial index so in their details, as every engine's do.
    if predicate.is_some() {
        details.push("Partial".to_owned());
    }
    // A structure's index has one method for all its parts, as every engine's: MongoDB's B-tree index unless a key
    // names a special type (`2dsphere`, `text`, `hashed`, …). Each part says its own direction or type, as
    // PostgreSQL's `name DESC` does.
    let method = key.values().find_map(|value| if let Bson::String(kind) = value { Some(kind.clone()) } else { None }).unwrap_or_else(|| "btree".into());
    key.iter()
        .enumerate()
        .map(|(position, (field, direction))| {
            let text = match (direction, integer(Some(direction))) {
                (_, Some(number)) if number > 0 => field.clone(),
                (_, Some(number)) if number < 0 => format!("{field} DESC"),
                (Bson::String(kind), _) => format!("{field} {kind}"),
                (value, _) => format!("{field} {}", extjson::text(value, Mode::Relaxed, Layout::Compact)),
            };
            Ok(IndexPart {
                name: name.to_owned(),
                kind: if unique { "Unique".into() } else { "Index".into() },
                method: method.clone(),
                position: position as i64 + 1,
                key_part: Text { text, truncated: false },
                details: details.join(", "),
                predicate: predicate.as_ref().map(|text| Text { text: text.text.clone(), truncated: text.truncated }),
            })
        })
        .collect()
}

/// The structure's columns and MongoDB's field list of a sample, cut at the same [`crate::structure::ROW_LIMIT`]: the
/// app checks that they name the same fields in the same order. The flag says the sample had more fields.
fn sampled_columns(mut fields: Vec<FieldStats>, sampled: u32, kind: Kind) -> (Vec<StructureColumn>, Vec<FieldStats>, bool) {
    let truncated = fields.len() > crate::structure::ROW_LIMIT;
    fields.truncate(crate::structure::ROW_LIMIT);
    let columns = fields
        .iter()
        .map(|field| StructureColumn {
            name: field.name.clone(),
            data_type: field.types.iter().map(|entry| entry.name.as_str()).collect::<Vec<_>>().join(", "),
            // Absent from some sampled documents, or null in some.
            nullable: field.count < sampled || field.types.iter().any(|entry| entry.name == "null"),
            default: None,
            // A collection's `_id` has its unique index; a view's or time series measurement's need not.
            primary_key: i64::from(field.name == "_id" && kind == Kind::Collection),
            identity: false,
            generated: false,
            hidden: false,
        })
        .collect();
    (columns, fields, truncated)
}

/// `relation-structure`: sampled fields with their types, indexes, the collection's options and its estimated count.
pub async fn relation_structure(source: &Source, object: &Object) -> Result<Structure, Issue> {
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    let kind = checked_object(object)?;
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let database = object.schema.as_str();
        let listing = doc! {"listCollections": 1, "filter": {"name": &object.name}, "authorizedCollections": true, "nameOnly": false, "cursor": {}};
        let (entries, _) = session.documents(database, listing, 2).await?;
        let entry = entries.into_iter().find(|entry| entry.get_str("name").ok() == Some(object.name.as_str())).ok_or(Issue::Failed)?;
        if entry.get_str("type").ok().and_then(Kind::from_server) != Some(kind) {
            return Err(Issue::Failed);
        }
        let options = entry.get_document("options").cloned().unwrap_or_default();
        let sample = doc! {
            "aggregate": &object.name,
            // `$sample` answers in random order; sorting by `_id` keeps the fields' first-seen order stable.
            "pipeline": [{"$sample": {"size": SAMPLE_SIZE}}, {"$sort": {"_id": 1}}],
            "cursor": {"batchSize": SAMPLE_SIZE},
            "maxTimeMS": session.max_time_ms(),
            "readConcern": {"level": "local"},
        };
        let (documents, _) = session.documents(database, sample, SAMPLE_SIZE as usize).await?;
        let estimated_count = if kind == Kind::Collection {
            let reply = session.command(database, doc! {"count": &object.name, "maxTimeMS": session.max_time_ms()}).await?;
            Some(integer(reply.get("n")).ok_or(Issue::Failed)?)
        } else {
            None
        };
        let (mut indexes, mut indexes_truncated) = (Vec::new(), false);
        if kind != Kind::View {
            let (found, more) = session.documents(database, doc! {"listIndexes": &object.name, "cursor": {}}, crate::structure::ROW_LIMIT).await?;
            for index in found {
                for part in index_parts(&index)? {
                    if indexes.len() == crate::structure::ROW_LIMIT {
                        indexes_truncated = true;
                        break;
                    }
                    indexes.push(part);
                }
            }
            indexes_truncated |= more;
        }
        let sampled = u32::try_from(documents.len()).map_err(|_| Issue::Failed)?;
        let (columns, fields, columns_truncated) = sampled_columns(field_stats(&documents), sampled, kind);
        let capped = (options.get_bool("capped").ok() == Some(true))
            .then(|| Capped { size: integer(options.get("size")).unwrap_or(0), max: integer(options.get("max")).filter(|max| *max > 0) });
        let timeseries = options.get_document("timeseries").ok().and_then(|timeseries| {
            Some(TimeSeries {
                time_field: timeseries.get_str("timeField").ok()?.to_owned(),
                meta_field: timeseries.get_str("metaField").ok().map(str::to_owned),
                granularity: timeseries.get_str("granularity").ok().map(str::to_owned),
            })
        });
        let details = Details {
            collection_type: kind.server_type().to_owned(),
            estimated_count,
            sampled,
            fields,
            capped,
            timeseries,
            expire_after_seconds: integer(options.get("expireAfterSeconds")),
            validator: options.get_document("validator").ok().map(|validator| json_text(&Bson::Document(validator.clone()))),
            validation_level: options.get_str("validationLevel").ok().map(str::to_owned),
            validation_action: options.get_str("validationAction").ok().map(str::to_owned),
            view_on: options.get_str("viewOn").ok().map(str::to_owned),
            pipeline: options.get_array("pipeline").ok().map(|pipeline| json_text(&Bson::Array(pipeline.clone()))),
        };
        Ok(Structure {
            relation: object.clone(),
            columns,
            constraints: Vec::new(),
            indexes,
            definition: None,
            columns_truncated,
            constraints_truncated: false,
            indexes_truncated,
            timescale: None,
            clickhouse: None,
            redis: None,
            mongodb: Some(details),
        })
    })
    .await
}

/// A console text as a command, checked before any traffic; with `plan`, its query plan.
fn console_command(text: &str, plan: bool) -> Result<console::Console, Issue> {
    let mut parsed = console::parse(text).map_err(refusal_issue)?;
    if plan {
        parsed.command = match parsed.command {
            command @ Command::Explain(_) => command,
            command if command.explainable() => Command::Explain(Box::new(command)),
            _ => return Err(Issue::MongoDbCommandRefused),
        };
    }
    Ok(parsed)
}

/// The documents of a single reply, as rows: a count as `{count}`, distinct values one per row as `{value}`, stats as
/// they are without the server's session fields.
fn reply_documents(command: &Command, mut reply: Document) -> Result<Vec<Document>, Issue> {
    for key in ["ok", "$clusterTime", "operationTime"] {
        reply.remove(key);
    }
    Ok(match command {
        Command::Count { .. } => vec![doc! {"count": reply.get("n").cloned().ok_or(Issue::Failed)?}],
        Command::Distinct { .. } => reply.get_array("values").map_err(|_| Issue::Failed)?.iter().map(|value| doc! {"value": value.clone()}).collect(),
        _ => vec![reply],
    })
}

/// A plan's text, one line of indented relaxed Extended JSON per row.
fn plan_lines(reply: &Document) -> Vec<String> {
    let mut reply = reply.clone();
    for key in ["ok", "$clusterTime", "operationTime"] {
        reply.remove(key);
    }
    extjson::document_text(&reply, Mode::Relaxed, Layout::Pretty).lines().map(str::to_owned).collect()
}

/// `query` and `explain`: one console command as a grid of at most 200 rows within the grid's byte limit.
pub async fn run_query(source: &Source, request: &crate::postgres::QueryText<'_>, plan: bool) -> Result<crate::postgres::Answer, Issue> {
    use crate::postgres::{Answer, MAX_SQL_BYTES, QUERY_GRID_BYTES, QUERY_ROW_LIMIT};
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    if request.cursor.is_some() || request.span.is_some() || request.parameters.is_some() || request.sql.len() > MAX_SQL_BYTES {
        return Err(Issue::Failed);
    }
    let parsed = console_command(request.sql, plan)?;
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let database = parsed.database.clone().unwrap_or_else(|| session.database.clone());
        let started = std::time::Instant::now();
        let command = parsed.command.build(session.max_time_ms(), QUERY_ROW_LIMIT as i64 + 1);
        let mut grid = if let Command::Explain(_) = parsed.command {
            let reply = session.command(&database, command).await?;
            let lines = plan_lines(&reply);
            let more_rows = lines.len() > QUERY_ROW_LIMIT;
            let rows = lines.iter().take(QUERY_ROW_LIMIT).map(|line| vec![values::bounded_text(line.as_bytes())]).collect();
            Grid { columns: vec!["plan".into()], rows, more_rows, hidden_columns: 0 }
        } else {
            let (documents, more) = match parsed.command.reply() {
                console::Reply::Cursor => session.documents(&database, command, QUERY_ROW_LIMIT).await?,
                console::Reply::Single => {
                    let mut documents = reply_documents(&parsed.command, session.command(&database, command).await?)?;
                    let more = documents.len() > QUERY_ROW_LIMIT;
                    documents.truncate(QUERY_ROW_LIMIT);
                    (documents, more)
                }
            };
            document_grid(&documents, more)
        };
        let elapsed_ms = started.elapsed().as_millis();
        // The rows that fit the grid's byte limit.
        let rows = std::mem::take(&mut grid.rows);
        let mut remaining = QUERY_GRID_BYTES.checked_sub(crate::json::go_encoded_len(&grid)).ok_or(Issue::Failed)?;
        for row in rows {
            let cost = crate::json::go_encoded_len(&row) + usize::from(!grid.rows.is_empty());
            if cost > remaining {
                grid.more_rows = true;
                break;
            }
            remaining -= cost;
            grid.rows.push(row);
        }
        Ok(Answer::Preview { grid, elapsed_ms, span: None })
    })
    .await
}

/// Documents written to an export: JSON Lines as one canonical Extended JSON document per line, CSV with a header of
/// the top-level fields.
struct Writer {
    format: Format,
    /// The CSV header, once known.
    columns: Option<Vec<String>>,
    /// Documents held until the CSV header is known.
    held: Vec<Document>,
    held_bytes: usize,
    count: u32,
}

impl Writer {
    fn new(format: Format) -> Self {
        Self { format, columns: None, held: Vec::new(), held_bytes: 0, count: 0 }
    }

    async fn document(&mut self, document: Document, frames: &mut Frames) -> Result<(), Issue> {
        if self.count as usize + self.held.len() >= export::MAX_ROWS as usize {
            return Err(Issue::Failed);
        }
        match self.format {
            Format::Jsonl => self.write(&document, frames).await,
            Format::Csv if self.columns.is_some() => self.write(&document, frames).await,
            Format::Csv => {
                self.held_bytes += document.iter().map(|(key, value)| key.len() + extjson::text(value, Mode::Relaxed, Layout::Compact).len()).sum::<usize>();
                self.held.push(document);
                if self.held.len() >= CSV_HEADER_DOCUMENTS || self.held_bytes > CSV_HEADER_BYTES {
                    self.release(frames).await?;
                }
                Ok(())
            }
        }
    }

    /// Fix the CSV header from the held documents and write them.
    async fn release(&mut self, frames: &mut Frames) -> Result<(), Issue> {
        if self.format != Format::Csv || self.columns.is_some() {
            return Ok(());
        }
        let columns = columns_of(&self.held);
        if columns.len() > export::MAX_FIELDS {
            return Err(Issue::Failed);
        }
        frames.push(&export::csv_record(&columns))?;
        self.columns = Some(columns);
        for document in std::mem::take(&mut self.held) {
            self.write(&document, frames).await?;
        }
        Ok(())
    }

    async fn write(&mut self, document: &Document, frames: &mut Frames) -> Result<(), Issue> {
        match self.format {
            Format::Jsonl => {
                let mut line = extjson::document_text(document, Mode::Canonical, Layout::Compact);
                line.push('\n');
                frames.push(line.as_bytes())?;
            }
            Format::Csv => {
                let columns = self.columns.as_ref().ok_or(Issue::Failed)?;
                // A field the header does not have would be lost: the export fails instead (JSON Lines keeps it).
                if document.keys().any(|key| !columns.contains(key)) {
                    return Err(Issue::Failed);
                }
                let fields = columns.iter().map(|column| csv_cell(document.get(column))).collect::<Result<Vec<_>, Issue>>()?;
                frames.push(&export::csv_record(&fields))?;
            }
        }
        self.count += 1;
        frames.flush(false).await
    }
}

/// A CSV cell in the export dialect: an absent field `\N`, a string its text (protected from spreadsheet formulas),
/// any other value its relaxed Extended JSON (`null`, `12`, `{"$oid": "…"}`).
fn csv_cell(value: Option<&Bson>) -> Result<String, Issue> {
    match value {
        None => Ok("\\N".to_owned()),
        Some(Bson::String(text)) => {
            if export::formula(text) {
                export::csv_text(&format!("'{text}"))
            } else {
                export::csv_text(text)
            }
        }
        Some(value) => export::csv_text(&extjson::text(value, Mode::Relaxed, Layout::Compact)),
    }
}

/// What an export reads.
enum Target {
    Console(console::Console),
    Object(Plan),
}

/// `native-export-csv` and `native-export-jsonl`: a console command's whole result (the command runs again), or every
/// document of an object that the grid's filter matches, in the grid's order, at most [`export::MAX_ROWS`].
pub async fn export(source: &Source, format: Format, rows: Rows<'_>) -> Result<(), export::Exit> {
    Client::new(source, export::BUDGET)?;
    let (target, object) = match rows {
        Rows::Query { sql, parameters } => {
            if parameters.is_some() || !export::sql_size_valid(sql) {
                return Err(export::Exit::Failure);
            }
            let parsed = console_command(sql, false)?;
            // A plan is not rows to export.
            if matches!(parsed.command, Command::Explain(_)) {
                return Err(export::Exit::Failure);
            }
            (Target::Console(parsed), None)
        }
        Rows::Relation { object, browse } => {
            let kind = checked_object(object)?;
            let paging = paging(browse)?;
            // An export starts at the first document.
            if paging.page != 0 || paging.after.is_some() {
                return Err(export::Exit::Failure);
            }
            (Target::Object(plan(kind, &paging)?), Some(object))
        }
    };
    let mut frames = Frames::default();
    let count = with_session(source, export::BUDGET, async |session| {
        let mut writer = Writer::new(format);
        let limit = i64::from(export::MAX_ROWS) + 1;
        let (database, command) = match &target {
            Target::Console(parsed) => {
                (parsed.database.clone().unwrap_or_else(|| session.database.clone()), parsed.command.build(session.max_time_ms(), EXPORT_BATCH))
            }
            Target::Object(plan) => {
                let object = object.ok_or(Issue::Failed)?;
                (object.schema.clone(), find_command(object, plan, limit, EXPORT_BATCH, session.max_time_ms()))
            }
        };
        let single = matches!(&target, Target::Console(parsed) if parsed.command.reply() == console::Reply::Single);
        if single {
            let Target::Console(parsed) = &target else { return Err(Issue::Failed) };
            for document in reply_documents(&parsed.command, session.command(&database, command).await?)? {
                writer.document(document, &mut frames).await?;
            }
        } else {
            let mut cursor = session.cursor(&database, command).await?;
            while cursor.advance().await.map_err(|error| issue_for(&error))? {
                let document: Document = cursor.deserialize_current().map_err(|_| Issue::Failed)?;
                writer.document(document, &mut frames).await?;
            }
        }
        writer.release(&mut frames).await?;
        frames.flush(true).await?;
        Ok(writer.count)
    })
    .await?;
    Ok(frames.finish(count).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(edit: impl FnOnce(&mut serde_json::Value)) -> Source {
        let mut value = serde_json::json!({"engine": "mongodb", "host": "127.0.0.1", "port": 27017, "database": "admin", "user": "reader", "password": "p", "read_only": true});
        edit(&mut value);
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn only_read_only_direct_connections_are_read() {
        assert!(valid_source(&source(|_| {})));
        assert!(Client::new(&source(|_| {}), DEFAULT_OPERATION_TIMEOUT).is_ok());
        for edit in [
            (|value: &mut serde_json::Value| value["read_only"] = false.into()) as fn(&mut serde_json::Value),
            |value| value["engine"] = "redis".into(),
            |value| value["ssh_bastion"] = "jump".into(),
            |value| value["client_certificate_pem"] = "x".into(),
            |value| value["local_plaintext"] = true.into(),
            |value| value["mysql_session_time_zone"] = "+00:00".into(),
        ] {
            assert!(!valid_source(&source(edit)));
        }
        // An authentication database the server cannot have, a missing user, a list of hosts: refused before traffic.
        for edit in [
            (|value: &mut serde_json::Value| value["database"] = "a.b".into()) as fn(&mut serde_json::Value),
            |value| value["database"] = "".into(),
            |value| value["database"] = "a b".into(),
            |value| value["user"] = "".into(),
            |value| value["host"] = "a,b".into(),
            |value| value["port"] = 0.into(),
        ] {
            assert_eq!(Client::new(&source(edit), DEFAULT_OPERATION_TIMEOUT).err(), Some(Issue::Failed));
        }
        assert_eq!(
            Client::new(&source(|value| value["ca_certificate_pem"] = "not a certificate".into()), DEFAULT_OPERATION_TIMEOUT).err(),
            Some(Issue::TlsFailed)
        );
    }

    #[test]
    fn releases_and_impostors_are_gated() {
        for version in ["7.0.0", "7.0.14", "8.0.0", "8.2.1", "8.12.3"] {
            assert!(supported(version), "{version}");
        }
        for version in ["6.0.19", "7.1.0", "7.3.2", "9.0.0", "5.0.0", "8.0", "8", "8.0.4-rc0", "x.y.z", ""] {
            assert!(!supported(version), "{version}");
        }
        let git = "0123456789abcdef0123456789abcdef01234567";
        let hello = doc! {"isWritablePrimary": true, "maxWireVersion": 25};
        assert_eq!(check_build(&hello, &doc! {"version": "8.0.4", "gitVersion": git}), Ok(()));
        // A replica set secondary reads too.
        assert_eq!(check_build(&doc! {"secondary": true, "setName": "rs0", "maxWireVersion": 25_i64}, &doc! {"version": "8.0.4", "gitVersion": git}), Ok(()));
        assert_eq!(
            check_build(&doc! {"msg": "isdbgrid", "maxWireVersion": 25}, &doc! {"version": "8.0.4", "gitVersion": git}),
            Err(Issue::UnsupportedMongoDbServer)
        );
        assert_eq!(
            check_build(&doc! {"arbiterOnly": true, "maxWireVersion": 25}, &doc! {"version": "8.0.4", "gitVersion": git}),
            Err(Issue::UnsupportedMongoDbServer)
        );
        assert_eq!(check_build(&hello, &doc! {"version": "6.0.19", "gitVersion": git}), Err(Issue::UnsupportedMongoDbServer));
        // Amazon DocumentDB 5.0 answers with wire version 13 and its own release number.
        assert_eq!(check_build(&doc! {"maxWireVersion": 13}, &doc! {"version": "5.0.0", "gitVersion": git}), Err(Issue::UnsupportedMongoDbServer));
        assert_eq!(check_build(&doc! {"maxWireVersion": 13}, &doc! {"version": "7.0.0", "gitVersion": git}), Err(Issue::UnsupportedMongoDbServer));
        // FerretDB speaks the protocol and claims a 7.0 release, with fields of its own.
        assert_eq!(check_build(&hello, &doc! {"version": "7.0.77", "gitVersion": git, "ferretdb": {"version": "v2.0.0"}}), Err(Issue::NotMongoDb));
        assert_eq!(check_build(&hello, &doc! {"version": "8.0.4", "gitVersion": "unknown"}), Err(Issue::NotMongoDb));
        assert_eq!(check_build(&hello, &doc! {"gitVersion": git}), Err(Issue::NotMongoDb));
        assert_eq!(check_build(&doc! {}, &doc! {"version": "8.0.4", "gitVersion": git}), Err(Issue::NotMongoDb));
    }

    #[test]
    fn server_codes_map_to_issues() {
        for (code, issue) in [
            (18, Issue::AuthenticationFailed),
            (13, Issue::PermissionDenied),
            (50, Issue::Timeout),
            (10107, Issue::ConnectionFailed),
            (13435, Issue::ConnectionFailed),
            (91, Issue::ConnectionFailed),
            (2, Issue::SyntaxError),
            (9, Issue::SyntaxError),
            (40324, Issue::SyntaxError),
            (26, Issue::Failed),
            (59, Issue::Failed),
            (11000, Issue::Failed),
        ] {
            assert_eq!(issue_for_code(code), issue, "{code}");
        }
    }

    #[test]
    fn columns_are_the_union_of_top_level_fields() {
        let documents = [doc! {"b": 1, "_id": 1, "a": 2}, doc! {"c": 3, "a": 4}, doc! {"_id": 2, "d": {"x": [1]}}];
        assert_eq!(columns_of(&documents), ["_id", "b", "a", "c", "d"]);
        assert_eq!(columns_of(&[]), ["_id"]);
        assert_eq!(columns_of(&[doc! {"x": 1}]), ["x"]);
        assert_eq!(columns_of(&[doc! {}, doc! {}]), ["_id"]);
        let grid = document_grid(&documents, true);
        assert_eq!(grid.rows[1][0], Value { kind: "null", text: String::new() }, "an absent field");
        assert_eq!(grid.rows[0][1], Value { kind: "text", text: "1".into() });
        assert_eq!(grid.rows[2][4], Value { kind: "text", text: r#"{"x": [1]}"#.into() });
        assert!(grid.more_rows);
        // A string is quoted, so it is told apart from a number and from null.
        assert_eq!(cell(Some(&Bson::String("12".into()))).text, "\"12\"");
        assert_eq!(cell(Some(&Bson::Null)).text, "null");
        assert_eq!(cell(Some(&Bson::String("x".repeat(500)))).kind, "truncated");
        let wide: Document = (0..40).map(|index| (format!("f{index}"), Bson::Int32(index))).collect();
        let grid = document_grid(&[wide], false);
        assert_eq!((grid.columns.len(), grid.hidden_columns), (32, 8));
    }

    #[test]
    fn keyset_pages_cross_every_type() {
        let filter = after_filter(&Bson::Int32(5)).unwrap();
        let branches = filter.get_array("$or").unwrap();
        assert_eq!(branches[0], Bson::Document(doc! {"_id": {"$gt": 5}}));
        let later = branches[1].as_document().unwrap().get_document("_id").unwrap().get_array("$type").unwrap();
        assert_eq!(later.first(), Some(&Bson::String("string".into())));
        assert!(later.contains(&Bson::String("objectId".into())) && !later.contains(&Bson::String("long".into())));
        assert_eq!(after_filter(&Bson::MaxKey).unwrap().get_array("$or").unwrap().len(), 1);
        assert!(after_filter(&Bson::JavaScriptCode("x".into())).is_none());
        let paged = Paging { page: 2, after: Some(Bson::Int32(5)), filter: doc! {"a": 1}, ..Paging::default() };
        let page = plan(Kind::Collection, &paged).unwrap();
        assert!(page.keyset && page.skip == 0);
        assert_eq!(page.filter.get_array("$and").unwrap()[0], Bson::Document(doc! {"a": 1}));
        // A view pages by skipping, and only so far.
        assert!(!plan(Kind::View, &Paging { page: 3, ..Paging::default() }).unwrap().keyset);
        assert!(plan(Kind::View, &Paging { page: 201, ..Paging::default() }).is_err());
        let sorted = Paging { sorts: vec![("age".into(), true)], page: 1, ..Paging::default() };
        let page = plan(Kind::Collection, &sorted).unwrap();
        assert_eq!((page.sort, page.skip, page.keyset), (Some(doc! {"age": -1, "_id": 1}), 50, false));
    }

    #[test]
    fn browse_settings_carry_a_filter_document() {
        let parse = |json: &str| serde_json::from_str::<Browse>(json).unwrap();
        assert_eq!(paging(None), Ok(Paging::default()));
        let settings =
            paging(Some(&parse(r#"{"filters":[],"sorts":[{"column":"age","descending":true}],"page":1,"search":"{\"age\": {\"$gte\": 30}}"}"#))).unwrap();
        assert_eq!(settings.filter, doc! {"age": {"$gte": 30}});
        assert_eq!(settings.sorts, [("age".to_owned(), true)]);
        let after = paging(Some(&parse(r#"{"filters":[],"sorts":[],"page":1,"after":{"time":"{\"$oid\":\"56e1fc72e0c917e9c4714161\"}","skip":0}}"#))).unwrap();
        assert!(matches!(after.after, Some(Bson::ObjectId(_))));
        for (json, issue) in [
            (r#"{"filters":[{"column":"a","value":"x"}],"sorts":[],"page":0}"#, Issue::Failed),
            (r#"{"filters":[],"sorts":[{"column":"a.b","descending":false}],"page":0}"#, Issue::Failed),
            (r#"{"filters":[],"sorts":[{"column":"$a","descending":false}],"page":0}"#, Issue::Failed),
            (r#"{"filters":[],"sorts":[],"page":0,"search":"{a: 1}"}"#, Issue::SyntaxError),
            (r#"{"filters":[],"sorts":[],"page":0,"search":"{\"$where\": \"1\"}"}"#, Issue::MongoDbCommandRefused),
            (r#"{"filters":[],"sorts":[{"column":"a","descending":false}],"page":1,"after":{"time":"1","skip":0}}"#, Issue::Failed),
            (r#"{"filters":[],"sorts":[],"page":1,"after":{"time":"1","skip":3}}"#, Issue::Failed),
            (r#"{"filters":[],"sorts":[],"page":-1}"#, Issue::Failed),
        ] {
            assert_eq!(paging(Some(&parse(json))), Err(issue), "{json}");
        }
        assert!(checked_object(&Object { schema: "app".into(), name: "c".into(), kind: "table".into() }).is_err());
        assert!(checked_object(&Object { schema: "a.b".into(), name: "c".into(), kind: "collection".into() }).is_err());
        assert!(checked_object(&Object { schema: "app".into(), name: "system.views".into(), kind: "collection".into() }).is_err());
        assert_eq!(checked_object(&Object { schema: "app".into(), name: "c".into(), kind: "time series".into() }), Ok(Kind::TimeSeries));
    }

    #[test]
    fn samples_count_fields_and_types() {
        let documents = [doc! {"_id": 1, "a": "x"}, doc! {"_id": 2, "a": Bson::Null}, doc! {"_id": 3, "a": "y", "b": 1.5}];
        let stats = field_stats(&documents);
        assert!(field_stats(&[doc! {"": 1, "a": 1}]).iter().all(|field| !field.name.is_empty()));
        // A wide sample keeps the same fields in its columns and its field list, and says it was cut.
        let mut wide = doc! {"_id": 1};
        for index in 0..250 {
            wide.insert(format!("f{index}"), index);
        }
        let (columns, fields, truncated) = sampled_columns(field_stats(&[wide]), 1, Kind::Collection);
        assert!(truncated);
        assert_eq!((columns.len(), fields.len()), (crate::structure::ROW_LIMIT, crate::structure::ROW_LIMIT));
        assert!(columns.iter().zip(&fields).all(|(column, field)| column.name == field.name));
        assert_eq!((columns[0].name.as_str(), columns[0].primary_key, columns[1].nullable), ("_id", 1, false));
        let (_, _, truncated) = sampled_columns(field_stats(&documents), 3, Kind::View);
        assert!(!truncated);
        assert_eq!(
            stats[1],
            FieldStats { name: "a".into(), count: 3, types: vec![TypeCount { name: "string".into(), count: 2 }, TypeCount { name: "null".into(), count: 1 }] }
        );
        assert_eq!(stats[2].count, 1);
        let index = doc! {"v": 2, "key": {"a": 1, "b": -1, "loc": "2dsphere"}, "name": "a_1_b_-1", "unique": true, "sparse": true, "partialFilterExpression": {"a": {"$gt": 1}}};
        let parts = index_parts(&index).unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!((parts[0].kind.as_str(), parts[1].method.as_str(), parts[2].position), ("Unique", "2dsphere", 3));
        let keys: Vec<&str> = parts.iter().map(|part| part.key_part.text.as_str()).collect();
        assert_eq!(keys, ["a", "b DESC", "loc 2dsphere"]);
        let plain = index_parts(&doc! {"key": {"x": -1, "y": 1}, "name": "x_-1_y_1"}).unwrap();
        assert!(plain.iter().all(|part| part.method == "btree" && part.kind == "Index"));
        assert_eq!(parts[0].details, "sparse, Partial");
        assert!(parts[0].predicate.as_ref().unwrap().text.contains("$gt"));
    }

    #[test]
    fn console_replies_become_documents() {
        let count = Command::Count { collection: "c".into(), query: None, skip: None, limit: None, extra: console::Extra::default() };
        assert_eq!(reply_documents(&count, doc! {"n": 3, "ok": 1.0}).unwrap(), [doc! {"count": 3}]);
        let distinct = Command::Distinct { collection: "c".into(), key: "k".into(), query: Document::new(), extra: console::Extra::default() };
        assert_eq!(reply_documents(&distinct, doc! {"values": [1, "a"], "ok": 1.0}).unwrap(), [doc! {"value": 1}, doc! {"value": "a"}]);
        let stats = Command::DbStats { scale: None };
        assert_eq!(
            reply_documents(&stats, doc! {"db": "app", "ok": 1.0, "operationTime": Bson::Timestamp(::mongodb::bson::Timestamp { time: 1, increment: 1 })})
                .unwrap(),
            [doc! {"db": "app"}]
        );
        assert_eq!(plan_lines(&doc! {"queryPlanner": {"winningPlan": {"stage": "COLLSCAN"}}, "ok": 1.0}).len(), 7);
        assert_eq!(console_command("db.c.countDocuments({})", true).unwrap().command.explainable(), false);
        assert_eq!(console_command("db.c.getIndexes()", true).err(), Some(Issue::MongoDbCommandRefused));
        assert_eq!(console_command("db.c.insertOne({})", false).err(), Some(Issue::MongoDbCommandRefused));
        assert_eq!(console_command("db.c.find({a: 1})", false).err(), Some(Issue::SyntaxError));
    }

    #[test]
    fn exports_write_exact_values() {
        assert_eq!(csv_cell(None).unwrap(), "\\N");
        assert_eq!(csv_cell(Some(&Bson::String("=1+2".into()))).unwrap(), "'=1+2");
        assert_eq!(csv_cell(Some(&Bson::Null)).unwrap(), "null");
        assert_eq!(csv_cell(Some(&Bson::Int64(i64::MAX))).unwrap(), "9223372036854775807");
        assert_eq!(csv_cell(Some(&Bson::Decimal128("1.10".parse().unwrap()))).unwrap(), r#"{"$numberDecimal":"1.10"}"#);
        assert_eq!(search_pattern("a.b*(c)"), "a\\.b\\*\\(c\\)");
    }
}
