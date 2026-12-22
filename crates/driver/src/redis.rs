//! Redis, read-only, over RESP3 (`redis_resp.rs`) with the connection's verified TLS.
//!
//! Redis is not relational, so its data is fitted to the app's model as `docs/design/2026-12-22-redis.md` describes:
//!
//! - A logical database is an object's schema, as its number's text (`"0"`), and the profile's database is one too.
//! - A key is an object. Its name is the key's escaped text ([`key_name`]): printable UTF-8 as it is, `\` doubled,
//!   and control and format characters and bytes that are not UTF-8 as `\xHH`. The escape is one to one, so a name
//!   always leads back to exactly one key, whatever bytes the key holds.
//! - The object's kind is the key's type: `string`, `hash`, `list`, `set`, `sorted set`, `stream` or `json`.
//!
//! Keys are only ever listed with `SCAN` and a `COUNT`, under a hard cap of keys per request and of `SCAN` calls,
//! never with `KEYS`. Opening a key reads one page of its value with the type's own read command. The console runs
//! one allowlisted command that the server itself flags read-only (`redis_command.rs`).
//!
//! Redis has no read-only session the driver could ask for, so nothing but the driver's own commands and that
//! allowlist keep it read-only: every command the driver sends is a fixed read, and no write command is ever built.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use crate::browse::{self, Browse, Object, ObjectSearch};
use crate::export::{self, Format, Frames, Rows};
use crate::issue::Issue;
use crate::postgres::{DEFAULT_OPERATION_TIMEOUT, Grid, Limits};
use crate::redis_command::{self as command, Refusal};
use crate::redis_resp::{Connection, Frame, RespError, TlsStream};
use crate::source::{Source, valid_server_host};
use crate::structure::{Structure, StructureColumn};
use crate::values::{self, Value};

/// The `COUNT` of every `SCAN`, `HSCAN` and `SSCAN`: about this many slots of the table per call.
const SCAN_COUNT: &[u8] = b"1000";
/// The most `SCAN` calls one object list or search makes, about a million slots of the keyspace. A list cut short
/// says so (`more_objects`).
const MAX_SCANS: usize = 1000;
/// The most calls one walk through a collection makes before it fails: far more than its elements need unless the
/// server keeps answering with empty pages.
const MAX_WALK_CALLS: usize = 20_000;
/// The most elements a page of a hash, set or stream skips: those are read from their start, so the page number
/// bounds the work.
const MAX_SKIP: u64 = 100_000;
/// The longest object name, as the app accepts.
const NAME_BYTES: usize = 512;
/// The bytes of a string read to show it in a cell: more than a cell's text (192 bytes) or binary (64 bytes) preview,
/// so the preview knows it was cut.
const PREVIEW_BYTES: &[u8] = b"255";
/// How much of a nested value is written as text in a grid cell, and in an export.
const CELL_RENDER: usize = 256;
const EXPORT_RENDER: usize = 1 << 20;
/// The rows asked for per call when walking a list, sorted set or stream.
const CHUNK: usize = 1000;
/// The most logical databases listed when the server's own count is all that is known.
const MAX_DATABASES: u32 = 1024;

/// Whether the connection is one this driver reads Redis over: read-only, verified TLS straight to the server, a
/// password login (`default` for a server without ACL users). SSH routes and client certificates were not verified
/// against Redis.
pub(crate) fn valid_source(source: &Source) -> bool {
    source.engine == "redis" && source.read_only && source.direct_tls() && !source.uses_ssh() && !source.has_client_identity()
}

/// A key's type, as an object's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    String,
    Hash,
    List,
    Set,
    SortedSet,
    Stream,
    /// RedisJSON's document type (`ReJSON-RL`), read with `JSON.GET`.
    Json,
}

impl Kind {
    const ALL: [Self; 7] = [Self::String, Self::Hash, Self::List, Self::Set, Self::SortedSet, Self::Stream, Self::Json];

    /// The kind of a `TYPE` reply; `None` for `none` and for module types the driver does not read.
    fn from_type(name: &[u8]) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.redis_type().as_bytes() == name)
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }

    /// The object kind the app sees.
    fn name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Hash => "hash",
            Self::List => "list",
            Self::Set => "set",
            Self::SortedSet => "sorted set",
            Self::Stream => "stream",
            Self::Json => "json",
        }
    }

    /// What `TYPE` answers for it.
    fn redis_type(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Hash => "hash",
            Self::List => "list",
            Self::Set => "set",
            Self::SortedSet => "zset",
            Self::Stream => "stream",
            Self::Json => "ReJSON-RL",
        }
    }

    /// The grid's columns, with the type each one's structure row names.
    fn columns(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::String => &[("value", "bytes")],
            Self::Hash => &[("field", "bytes"), ("value", "bytes")],
            Self::List => &[("index", "integer"), ("value", "bytes")],
            Self::Set => &[("member", "bytes")],
            Self::SortedSet => &[("member", "bytes"), ("score", "double")],
            Self::Stream => &[("id", "stream id"), ("fields", "field-value pairs")],
            Self::Json => &[("value", "JSON")],
        }
    }

    fn column_names(self) -> Vec<String> {
        self.columns().iter().map(|(name, _)| (*name).to_owned()).collect()
    }

    /// The command that counts the key's elements (bytes of a string); JSON has no single one.
    fn length_command(self) -> Option<&'static [u8]> {
        match self {
            Self::String => Some(b"STRLEN"),
            Self::Hash => Some(b"HLEN"),
            Self::List => Some(b"LLEN"),
            Self::Set => Some(b"SCARD"),
            Self::SortedSet => Some(b"ZCARD"),
            Self::Stream => Some(b"XLEN"),
            Self::Json => None,
        }
    }
}

/// Whether a server is one the driver was built for: Redis 7.2 and later 7.x and every 8.x, or Valkey 8.x. Earlier
/// releases lack key specifications in `COMMAND INFO`, which the console's check needs; later majors were not seen.
/// Only Redis 8.12.2 was run live.
fn supported(server: &str, version: &str) -> bool {
    let mut parts = version.split('.');
    let mut number = || parts.next().filter(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))?.parse::<u64>().ok();
    let (Some(major), Some(minor)) = (number(), number()) else { return false };
    match server {
        "redis" => major == 8 || major == 7 && minor >= 2,
        "valkey" => major == 8,
        _ => false,
    }
}

/// The issue for a Redis error reply, by its code (the first word) only: the text after it can name users, keys and
/// grants, and never leaves the driver.
fn issue_for_error(text: &[u8]) -> Issue {
    let code = text.split(|byte| *byte == b' ').next().unwrap_or_default();
    match code {
        b"NOAUTH" | b"WRONGPASS" => Issue::AuthenticationFailed,
        // A read-only replica refusing a write, which the driver never sends.
        b"NOPERM" | b"READONLY" => Issue::PermissionDenied,
        // The server is not ready to serve: loading its data, or without its primary.
        b"LOADING" | b"MASTERDOWN" | b"TRYAGAIN" | b"CLUSTERDOWN" => Issue::ConnectionFailed,
        b"ERR" if text.starts_with(b"ERR syntax error") || text.starts_with(b"ERR wrong number of arguments") => Issue::SyntaxError,
        // WRONGTYPE (the key changed type), BUSY (a script runs), and the rest.
        _ => Issue::Failed,
    }
}

/// A transport failure after the handshake.
fn transport_issue(error: RespError) -> Issue {
    match error {
        RespError::Connection => Issue::ConnectionFailed,
        RespError::Tls => Issue::TlsFailed,
        RespError::Timeout => Issue::Timeout,
        RespError::Malformed | RespError::TooLarge => Issue::Failed,
    }
}

/// A logical database's number: decimal digits without a leading zero, within Redis's `int` range.
fn database(text: &str) -> Option<u32> {
    let valid = !text.is_empty() && text.len() <= 10 && text.bytes().all(|byte| byte.is_ascii_digit()) && (text == "0" || !text.starts_with('0'));
    valid.then(|| text.parse::<u32>().ok()).flatten().filter(|number| *number <= i32::MAX as u32)
}

/// A key's object name: printable UTF-8 as it is, `\` as `\\`, and control and format characters and bytes that are
/// not UTF-8 as `\xHH`. `None` for the empty key and for names longer than the app accepts.
pub(crate) fn key_name(key: &[u8]) -> Option<String> {
    if key.is_empty() {
        return None;
    }
    let mut name = String::with_capacity(key.len());
    for chunk in key.utf8_chunks() {
        for char in chunk.valid().chars() {
            match char {
                '\\' => name.push_str("\\\\"),
                char if char.is_control() || browse::refused_character(char) => {
                    let mut bytes = [0u8; 4];
                    for byte in char.encode_utf8(&mut bytes).bytes() {
                        name.push_str(&format!("\\x{byte:02x}"));
                    }
                }
                char => name.push(char),
            }
        }
        for byte in chunk.invalid() {
            name.push_str(&format!("\\x{byte:02x}"));
        }
        if name.len() > NAME_BYTES {
            return None;
        }
    }
    Some(name)
}

/// The key an object name stands for. Only the name [`key_name`] gives for it is accepted, so no two names lead to the
/// same key.
pub(crate) fn key_bytes(name: &str) -> Option<Vec<u8>> {
    let bytes = name.as_bytes();
    let mut key = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if bytes.get(at + 1) == Some(&b'\\') => {
                key.push(b'\\');
                at += 2;
            }
            b'\\' if bytes.get(at + 1) == Some(&b'x') => {
                let digit = |offset: usize| bytes.get(at + offset).filter(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte));
                let (high, low) = (digit(2)?, digit(3)?);
                key.push(u8::from_str_radix(std::str::from_utf8(&[*high, *low]).ok()?, 16).ok()?);
                at += 4;
            }
            b'\\' => return None,
            byte => {
                key.push(byte);
                at += 1;
            }
        }
    }
    (key_name(&key).as_deref() == Some(name)).then_some(key)
}

/// The user's search text as a glob that matches it anywhere in a key: `*`, `?`, `[`, `]` and `\` escaped, so they
/// match only themselves.
fn search_pattern(text: &str) -> Vec<u8> {
    let mut pattern = vec![b'*'];
    for &byte in text.as_bytes() {
        if matches!(byte, b'*' | b'?' | b'[' | b']' | b'\\') {
            pattern.push(b'\\');
        }
        pattern.push(byte);
    }
    pattern.push(b'*');
    pattern
}

/// The checked settings of a connection and the budget of one operation.
struct Client<'a> {
    source: &'a Source,
    config: Arc<rustls::ClientConfig>,
    name: rustls::pki_types::ServerName<'static>,
    deadline: tokio::time::Instant,
    database: u32,
}

impl<'a> Client<'a> {
    /// Check the settings before any traffic: a complete single server, a database number and verified TLS.
    fn new(source: &'a Source, budget: Duration) -> Result<Self, Issue> {
        if !valid_source(source) || !source.complete() || !valid_server_host(&source.host) {
            return Err(Issue::Failed);
        }
        let database = database(&source.database).ok_or(Issue::Failed)?;
        let config = crate::tls::client_config(source.ca_bundle(), None).map_err(|_| Issue::TlsFailed)?;
        let name = crate::tls::server_name(&source.host).map_err(|_| Issue::TlsFailed)?;
        Ok(Self { source, config, name, deadline: tokio::time::Instant::now() + budget, database })
    }

    /// Connect, log in with `HELLO 3 AUTH`, check the server, and select the profile's database.
    ///
    /// No plain `AUTH` fallback is needed: every accepted release has `HELLO`, and a server configured only with
    /// `requirepass` takes `HELLO 3 AUTH default <password>` too.
    async fn connect(&self) -> Result<Session, Issue> {
        let mut connection =
            Connection::open(&self.source.host, self.source.port, self.config.clone(), self.name.clone(), self.deadline).await.map_err(transport_issue)?;
        let hello =
            connection.command(&[b"HELLO", b"3", b"AUTH", self.source.user.as_bytes(), self.source.password.as_bytes()]).await.map_err(
                |error| match error {
                    // Whatever answered did not answer in RESP.
                    RespError::Malformed => Issue::NotRedis,
                    error => transport_issue(error),
                },
            )?;
        check_hello(&hello)?;
        let mut session = Session { connection, current: 0 };
        session.select(self.database).await?;
        Ok(session)
    }
}

/// The `HELLO 3` reply of a supported, standalone server.
fn check_hello(hello: &Frame) -> Result<(), Issue> {
    let pairs = match hello {
        Frame::Map(pairs) => pairs,
        // A server before RESP3, or one that does not know HELLO, is not one the driver reads.
        Frame::Error(text) if text.starts_with(b"NOPROTO") || text.starts_with(b"ERR unknown command") => return Err(Issue::UnsupportedRedisServer),
        Frame::Error(text) => return Err(issue_for_error(text)),
        _ => return Err(Issue::NotRedis),
    };
    let field = |name: &str| pairs.iter().find(|(key, _)| key.text() == Some(name)).map(|(_, value)| value);
    let (Some(server), Some(version), Some(mode)) = (field("server"), field("version"), field("mode")) else { return Err(Issue::NotRedis) };
    let (Some(server), Some(version), Some(mode)) = (server.text(), version.text(), mode.text()) else { return Err(Issue::NotRedis) };
    if field("proto") != Some(&Frame::Integer(3)) {
        return Err(Issue::NotRedis);
    }
    // A cluster node lists only its own slots' keys and refuses SELECT; a sentinel holds no data.
    if !supported(server, version) || mode != "standalone" {
        return Err(Issue::UnsupportedRedisServer);
    }
    Ok(())
}

/// A logged-in connection and the database it has selected.
struct Session {
    connection: Connection<TlsStream>,
    current: u32,
}

impl Session {
    /// The reply to one command, error replies included.
    async fn raw(&mut self, arguments: &[&[u8]]) -> Result<Frame, Issue> {
        self.connection.command(arguments).await.map_err(transport_issue)
    }

    /// The reply to one command; an error reply is its issue.
    async fn call(&mut self, arguments: &[&[u8]]) -> Result<Frame, Issue> {
        match self.raw(arguments).await? {
            Frame::Error(text) => Err(issue_for_error(&text)),
            reply => Ok(reply),
        }
    }

    async fn pipeline(&mut self, commands: &[Vec<&[u8]>]) -> Result<Vec<Frame>, Issue> {
        self.connection.pipeline(commands).await.map_err(transport_issue)
    }

    /// Select a logical database, unless it is selected already. A database past the server's count is like an
    /// unknown database of another engine.
    async fn select(&mut self, database: u32) -> Result<(), Issue> {
        if database == self.current {
            return Ok(());
        }
        match self.raw(&[b"SELECT", database.to_string().as_bytes()]).await? {
            Frame::Simple(ok) if ok == b"OK" => {
                self.current = database;
                Ok(())
            }
            Frame::Error(text) if text.starts_with(b"ERR DB index") => Err(Issue::ConnectionFailed),
            Frame::Error(text) => Err(issue_for_error(&text)),
            _ => Err(Issue::Failed),
        }
    }

    /// The type of a key, or `None` when it does not exist or is a type the driver does not read.
    async fn kind(&mut self, key: &[u8]) -> Result<Option<Kind>, Issue> {
        match self.call(&[b"TYPE", key]).await? {
            reply @ (Frame::Simple(_) | Frame::Bulk(_)) => Ok(reply.bytes().and_then(Kind::from_type)),
            _ => Err(Issue::Failed),
        }
    }

    /// The key must still have the kind it was listed with.
    async fn expect_kind(&mut self, key: &[u8], kind: Kind) -> Result<(), Issue> {
        if self.kind(key).await? == Some(kind) { Ok(()) } else { Err(Issue::Failed) }
    }

    /// The logical databases to list: those `INFO keyspace` names (the ones with keys), else every database `CONFIG GET
    /// databases` counts, else only the profile's.
    async fn databases(&mut self, profile: u32) -> Result<Vec<u32>, Issue> {
        match self.raw(&[b"INFO", b"keyspace"]).await? {
            Frame::Error(text) if text.starts_with(b"NOPERM") => {}
            Frame::Error(text) => return Err(issue_for_error(&text)),
            reply => {
                let text = reply.text().ok_or(Issue::Failed)?;
                let mut databases = Vec::new();
                for line in text.lines() {
                    if let Some((name, _)) = line.strip_prefix("db").and_then(|rest| rest.split_once(':')) {
                        databases.push(database(name).ok_or(Issue::Failed)?);
                    }
                }
                databases.sort_unstable();
                databases.dedup();
                return Ok(databases);
            }
        }
        match self.raw(&[b"CONFIG", b"GET", b"databases"]).await? {
            Frame::Error(text) if text.starts_with(b"NOPERM") => Ok(vec![profile]),
            Frame::Error(text) => Err(issue_for_error(&text)),
            Frame::Map(pairs) => {
                let count = pairs
                    .iter()
                    .find(|(key, _)| key.text() == Some("databases"))
                    .and_then(|(_, value)| value.text())
                    .and_then(|count| count.parse::<u32>().ok())
                    .ok_or(Issue::Failed)?;
                Ok((0..count.min(MAX_DATABASES)).collect())
            }
            _ => Err(Issue::Failed),
        }
    }

    /// One `SCAN` step: the next cursor and the keys.
    async fn scan(&mut self, cursor: &[u8], pattern: Option<&[u8]>) -> Result<(Vec<u8>, Vec<Vec<u8>>), Issue> {
        let mut arguments: Vec<&[u8]> = vec![b"SCAN", cursor];
        if let Some(pattern) = pattern {
            arguments.extend([&b"MATCH"[..], pattern]);
        }
        arguments.extend([&b"COUNT"[..], SCAN_COUNT]);
        let reply = self.call(&arguments).await?;
        cursor_page(&reply)
    }

    /// Run a console command after the server confirms it is read-only (`redis_command::server_allows`).
    async fn console(&mut self, arguments: &[Vec<u8>], info_name: &str) -> Result<Frame, Issue> {
        let info = self.call(&[b"COMMAND", b"INFO", info_name.as_bytes()]).await?;
        if !command::server_allows(info_name, &info) {
            return Err(Issue::RedisCommandRefused);
        }
        let arguments: Vec<&[u8]> = arguments.iter().map(Vec::as_slice).collect();
        self.call(&arguments).await
    }
}

/// A `SCAN`-family reply: `[cursor, [items…]]`, the cursor being decimal digits.
fn cursor_page(reply: &Frame) -> Result<(Vec<u8>, Vec<Vec<u8>>), Issue> {
    let Some([cursor, items]) = reply.items() else { return Err(Issue::Failed) };
    let cursor = cursor.bytes().filter(|cursor| !cursor.is_empty() && cursor.iter().all(u8::is_ascii_digit)).ok_or(Issue::Failed)?;
    let items = items.items().ok_or(Issue::Failed)?.iter().map(|item| item.bytes().map(<[u8]>::to_vec)).collect::<Option<Vec<_>>>().ok_or(Issue::Failed)?;
    Ok((cursor.to_vec(), items))
}

/// Run `work` on a logged-in session for `source`, within the budget and stopped by SIGTERM or the cancellation
/// event; a stopped request is a closed connection.
async fn with_session<T>(source: &Source, budget: Duration, work: impl AsyncFnOnce(&mut Session) -> Result<T, Issue>) -> Result<T, Issue> {
    let client = Client::new(source, budget)?;
    let mut limits = Limits::new(client.deadline.into_std(), true);
    limits
        .run(async {
            let mut session = client.connect().await?;
            work(&mut session).await
        })
        .await
}

/// `verify-profile`: a supported, standalone Redis answers over verified TLS with this login and database.
pub async fn verify_profile(source: &Source) -> Result<(), Issue> {
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |_| Ok(())).await
}

/// Up to `limit` readable keys of `databases`, matching `pattern` when there is one, in key order, and whether the
/// list is not the whole keyspace: the limit or the `SCAN` budget was reached, or a key was left out because its
/// type is not read here, its name is empty or too long, or its database could not be selected.
async fn collect_keys(session: &mut Session, databases: &[u32], pattern: Option<&[u8]>, limit: usize) -> Result<(Vec<Object>, bool), Issue> {
    let mut found: Vec<(u32, Vec<u8>, Kind)> = Vec::new();
    let mut more = false;
    let mut scans = 0;
    'databases: for &database in databases {
        match session.select(database).await {
            Err(Issue::PermissionDenied) => {
                more = true;
                continue;
            }
            result => result?,
        }
        // SCAN may return a key more than once; each is listed once.
        let mut seen = HashSet::new();
        let mut cursor = b"0".to_vec();
        loop {
            if scans == MAX_SCANS {
                more = true;
                break 'databases;
            }
            scans += 1;
            let (next, keys) = session.scan(&cursor, pattern).await?;
            let fresh: Vec<Vec<u8>> = keys.into_iter().filter(|key| seen.insert(key.clone())).collect();
            if !fresh.is_empty() {
                let commands: Vec<Vec<&[u8]>> = fresh.iter().map(|key| vec![&b"TYPE"[..], key]).collect();
                let types = session.pipeline(&commands).await?;
                for (key, reply) in fresh.into_iter().zip(types) {
                    let name = match &reply {
                        Frame::Simple(name) | Frame::Bulk(name) => name,
                        // SCAN ignores the login's key patterns, TYPE does not: a key the login may not read is left
                        // out, and the list says it is not the whole keyspace.
                        Frame::Error(text) if text.starts_with(b"NOPERM") => {
                            more = true;
                            continue;
                        }
                        Frame::Error(text) => return Err(issue_for_error(text)),
                        _ => return Err(Issue::Failed),
                    };
                    match (Kind::from_type(name), key_name(&key)) {
                        (Some(kind), Some(_)) => found.push((database, key, kind)),
                        // Deleted or expired since SCAN returned it.
                        (None, _) if name == b"none" => {}
                        _ => more = true,
                    }
                }
            }
            if found.len() > limit {
                more = true;
                break 'databases;
            }
            if next == b"0" {
                break;
            }
            cursor = next;
        }
    }
    found.sort_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)));
    found.truncate(limit);
    let objects = found
        .into_iter()
        .map(|(database, key, kind)| Object { schema: database.to_string(), name: key_name(&key).unwrap_or_default(), kind: kind.name().to_owned() })
        .collect();
    Ok((objects, more))
}

/// `objects`: up to [`browse::OBJECT_LIMIT`] keys of every listed database.
pub async fn list_objects(source: &Source) -> Result<(Vec<Object>, bool), Issue> {
    let profile = Client::new(source, DEFAULT_OPERATION_TIMEOUT)?.database;
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let databases = session.databases(profile).await?;
        collect_keys(session, &databases, None, browse::OBJECT_LIMIT).await
    })
    .await
}

/// `lookup-object`: the key with exactly this database and name, if it exists and is a type read here.
pub async fn lookup_object(source: &Source, object: &Object) -> Result<Vec<Object>, Issue> {
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    if !object.kind.is_empty() {
        return Err(Issue::Failed);
    }
    let database = database(&object.schema).ok_or(Issue::Failed)?;
    let key = key_bytes(&object.name).ok_or(Issue::Failed)?;
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        session.select(database).await?;
        let kind = session.kind(&key).await?;
        Ok(kind.map(|kind| Object { schema: object.schema.clone(), name: object.name.clone(), kind: kind.name().to_owned() }).into_iter().collect())
    })
    .await
}

/// `search-objects`: up to [`browse::SEARCH_PAGE`] keys that contain the text, as bytes and with case, in every
/// listed database. The app sends neither a schema nor a cursor; `SCAN` has no order to continue from.
pub async fn search_objects(source: &Source, search: &ObjectSearch) -> Result<(Vec<Object>, bool), Issue> {
    let profile = Client::new(source, DEFAULT_OPERATION_TIMEOUT)?.database;
    if search.query.is_empty() || search.query.len() > 1024 || search.query.contains('\0') || search.schema.is_some() || search.after.is_some() {
        return Err(Issue::Failed);
    }
    let pattern = search_pattern(&search.query);
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let databases = session.databases(profile).await?;
        collect_keys(session, &databases, Some(&pattern), browse::SEARCH_PAGE).await
    })
    .await
}

/// One value of a row, as the grid shows it and an export writes it.
#[derive(Debug, Clone, PartialEq)]
enum Cell {
    Null,
    /// A Redis string: binary safe.
    Bytes(Vec<u8>),
    Integer(i64),
    /// A double or big number's exact text.
    Number(String),
    Bool(bool),
    /// Text the driver wrote: a nested value or a stream entry's fields.
    Text(String),
}

impl Cell {
    /// The cell of a reply value; an aggregate is written as text, at most `limit` bytes of it, and `None` when an
    /// export would need more.
    fn of(frame: &Frame, limit: usize, cut: bool) -> Option<Self> {
        Some(match frame {
            Frame::Null => Self::Null,
            Frame::Bulk(bytes) | Frame::Simple(bytes) | Frame::Verbatim(bytes) => Self::Bytes(bytes.clone()),
            Frame::Integer(value) => Self::Integer(*value),
            Frame::Double(text) | Frame::BigNumber(text) => Self::Number(text.clone()),
            Frame::Boolean(value) => Self::Bool(*value),
            frame => {
                let mut text = String::new();
                if !render(frame, &mut text, limit) && !cut {
                    return None;
                }
                Self::Text(text)
            }
        })
    }

    /// The grid's preview of the value.
    fn value(&self) -> Value {
        match self {
            Self::Null => Value { kind: "null", text: String::new() },
            Self::Bytes(bytes) => bytes_value(bytes),
            Self::Integer(value) => values::bounded_text(value.to_string().as_bytes()),
            Self::Number(text) | Self::Text(text) => values::bounded_text(text.as_bytes()),
            Self::Bool(value) => values::bounded_text(if *value { b"true" } else { b"false" }),
        }
    }
}

/// A Redis string as a cell: UTF-8 text as text, anything else as bytes.
fn bytes_value(bytes: &[u8]) -> Value {
    if std::str::from_utf8(bytes).is_ok() { values::bounded_text(bytes) } else { values::binary_preview(bytes) }
}

/// A value written as text, redis-cli style: strings quoted with escapes, arrays in brackets, maps in braces. `false`
/// when it was cut at `limit` bytes (the text then ends with `…`). An error inside a reply is written without its
/// text.
fn render(frame: &Frame, out: &mut String, limit: usize) -> bool {
    // An explicit stack: a reply may nest as deep as the reader allows.
    enum Step<'a> {
        Value(&'a Frame),
        Text(&'static str),
    }
    let mut steps = vec![Step::Value(frame)];
    while let Some(step) = steps.pop() {
        if out.len() > limit {
            let mut end = limit;
            while !out.is_char_boundary(end) {
                end -= 1;
            }
            out.truncate(end);
            out.push('…');
            return false;
        }
        let frame = match step {
            Step::Text(text) => {
                out.push_str(text);
                continue;
            }
            Step::Value(frame) => frame,
        };
        match frame {
            Frame::Null => out.push_str("(nil)"),
            Frame::Error(_) => out.push_str("(error)"),
            Frame::Bulk(bytes) | Frame::Simple(bytes) | Frame::Verbatim(bytes) => quote(bytes, out),
            Frame::Integer(value) => out.push_str(&value.to_string()),
            Frame::Double(text) | Frame::BigNumber(text) => out.push_str(text),
            Frame::Boolean(value) => out.push_str(if *value { "true" } else { "false" }),
            Frame::Array(items) | Frame::Set(items) | Frame::Push(items) => {
                out.push('[');
                steps.push(Step::Text("]"));
                for (index, item) in items.iter().enumerate().rev() {
                    steps.push(Step::Value(item));
                    if index > 0 {
                        steps.push(Step::Text(", "));
                    }
                }
            }
            Frame::Map(pairs) => {
                out.push('{');
                steps.push(Step::Text("}"));
                for (index, (key, value)) in pairs.iter().enumerate().rev() {
                    steps.push(Step::Value(value));
                    steps.push(Step::Text(": "));
                    steps.push(Step::Value(key));
                    if index > 0 {
                        steps.push(Step::Text(", "));
                    }
                }
            }
        }
    }
    if out.len() > limit {
        let mut end = limit;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push('…');
        return false;
    }
    true
}

/// Bytes in double quotes: `"` and `\` escaped, line breaks and tabs as `\n`, `\r`, `\t`, other control and format
/// characters and bytes that are not UTF-8 as `\xHH`.
fn quote(bytes: &[u8], out: &mut String) {
    out.push('"');
    for chunk in bytes.utf8_chunks() {
        for char in chunk.valid().chars() {
            match char {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                char if char.is_control() || browse::refused_character(char) => {
                    let mut buffer = [0u8; 4];
                    for byte in char.encode_utf8(&mut buffer).bytes() {
                        out.push_str(&format!("\\x{byte:02x}"));
                    }
                }
                char => out.push(char),
            }
        }
        for byte in chunk.invalid() {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
    out.push('"');
}

/// The rows of a flat `[a, b, a, b, …]` reply, or of a map, as pairs.
fn pairs_of(frame: &Frame) -> Result<Vec<(&Frame, &Frame)>, Issue> {
    if let Some(pairs) = frame.pairs() {
        return Ok(pairs.iter().map(|(key, value)| (key, value)).collect());
    }
    let items = frame.items().ok_or(Issue::Failed)?;
    if items.len() % 2 != 0 {
        return Err(Issue::Failed);
    }
    Ok(items.chunks_exact(2).map(|pair| (&pair[0], &pair[1])).collect())
}

/// A string value of a reply, as bytes.
fn string(frame: &Frame) -> Result<Vec<u8>, Issue> {
    frame.bytes().map(<[u8]>::to_vec).ok_or(Issue::Failed)
}

/// A stream entry's fields as text: `"field": "value", …`.
fn stream_fields(fields: &Frame, limit: usize, cut: bool) -> Result<Cell, Issue> {
    let mut text = String::new();
    for (index, (field, value)) in pairs_of(fields)?.into_iter().enumerate() {
        if index > 0 {
            text.push_str(", ");
        }
        quote(field.bytes().ok_or(Issue::Failed)?, &mut text);
        text.push_str(": ");
        quote(value.bytes().ok_or(Issue::Failed)?, &mut text);
        if text.len() > limit {
            if !cut {
                return Err(Issue::Failed);
            }
            let mut end = limit;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            text.push('…');
            break;
        }
    }
    Ok(Cell::Text(text))
}

/// A walk through a collection's elements, in the order its read command gives them, a chunk at a time.
enum Walk {
    /// Lists and sorted sets read by rank: the next rank, or `None` once the end was read.
    List(Option<i64>),
    SortedSet(Option<i64>),
    /// Hashes and sets read with their SCAN command: the next cursor (or `None` once it came back to 0), and the
    /// members seen so far, since a SCAN may return a member more than once.
    Hash(Option<Vec<u8>>, HashSet<Vec<u8>>),
    Set(Option<Vec<u8>>, HashSet<Vec<u8>>),
    /// Streams read by id: where the next chunk starts (`-`, then just after the last id read), or `None` at the end.
    Stream(Option<Vec<u8>>),
}

impl Walk {
    /// A walk from `rank` (lists and sorted sets only; others start at their beginning). Strings and JSON are not
    /// collections.
    fn new(kind: Kind, rank: i64) -> Option<Self> {
        match kind {
            Kind::List => Some(Self::List(Some(rank))),
            Kind::SortedSet => Some(Self::SortedSet(Some(rank))),
            Kind::Hash => Some(Self::Hash(Some(b"0".to_vec()), HashSet::new())),
            Kind::Set => Some(Self::Set(Some(b"0".to_vec()), HashSet::new())),
            Kind::Stream => Some(Self::Stream(Some(b"-".to_vec()))),
            Kind::String | Kind::Json => None,
        }
    }

    /// The next rows, at most `want` of them for lists, sorted sets and streams (hashes and sets give what one SCAN
    /// call gives, possibly none); `None` once the walk is over. Cells of nested text are cut for the grid with
    /// `cut`, or fail an export without it.
    async fn next(&mut self, session: &mut Session, key: &[u8], want: usize, cut: bool) -> Result<Option<Vec<Vec<Cell>>>, Issue> {
        let limit = if cut { CELL_RENDER } else { EXPORT_RENDER };
        let want = want.max(1);
        match self {
            Self::List(next) => {
                let Some(start) = *next else { return Ok(None) };
                let stop = start + want as i64 - 1;
                let reply = session.call(&[b"LRANGE", key, start.to_string().as_bytes(), stop.to_string().as_bytes()]).await?;
                let items = reply.items().ok_or(Issue::Failed)?;
                let rows = items
                    .iter()
                    .enumerate()
                    .map(|(offset, item)| Ok(vec![Cell::Integer(start + offset as i64), Cell::Bytes(string(item)?)]))
                    .collect::<Result<Vec<_>, Issue>>()?;
                *next = (items.len() == want).then_some(start + want as i64);
                Ok(Some(rows))
            }
            Self::SortedSet(next) => {
                let Some(start) = *next else { return Ok(None) };
                let stop = start + want as i64 - 1;
                let reply = session.call(&[b"ZRANGE", key, start.to_string().as_bytes(), stop.to_string().as_bytes(), b"WITHSCORES"]).await?;
                let items = reply.items().ok_or(Issue::Failed)?;
                // RESP3 pairs each member with its score; a flat list is the RESP2 shape.
                let pairs: Vec<(&Frame, &Frame)> = if items.iter().all(|item| item.items().is_some_and(|pair| pair.len() == 2)) {
                    items.iter().filter_map(|item| item.items()).map(|pair| (&pair[0], &pair[1])).collect()
                } else {
                    pairs_of(&reply)?
                };
                let rows = pairs
                    .iter()
                    .map(|(member, score)| {
                        let score = match score {
                            Frame::Double(text) => text.clone(),
                            // RESP2 sends scores as strings.
                            score => score.text().ok_or(Issue::Failed)?.to_owned(),
                        };
                        Ok(vec![Cell::Bytes(string(member)?), Cell::Number(score)])
                    })
                    .collect::<Result<Vec<_>, Issue>>()?;
                *next = (pairs.len() == want).then_some(start + want as i64);
                Ok(Some(rows))
            }
            Self::Hash(cursor, seen) => scan_step(session, key, true, cursor, seen).await,
            Self::Set(cursor, seen) => scan_step(session, key, false, cursor, seen).await,
            Self::Stream(next) => {
                let Some(start) = next.take() else { return Ok(None) };
                let reply = session.call(&[b"XRANGE", key, &start, b"+", b"COUNT", want.to_string().as_bytes()]).await?;
                let entries = reply.items().ok_or(Issue::Failed)?;
                let mut rows = Vec::with_capacity(entries.len());
                let mut last = None;
                for entry in entries {
                    let Some([id, fields]) = entry.items() else { return Err(Issue::Failed) };
                    let id = string(id)?;
                    rows.push(vec![Cell::Bytes(id.clone()), stream_fields(fields, limit, cut)?]);
                    last = Some(id);
                }
                if entries.len() == want {
                    // The next chunk starts just after the last id read (an exclusive range).
                    let mut after = b"(".to_vec();
                    after.extend_from_slice(&last.ok_or(Issue::Failed)?);
                    *next = Some(after);
                }
                Ok(Some(rows))
            }
        }
    }
}

/// One `HSCAN` (`hash`) or `SSCAN` step of a walk: the members not seen before, possibly none, and the next cursor
/// (`None` once it came back to 0).
async fn scan_step(
    session: &mut Session,
    key: &[u8],
    hash: bool,
    cursor: &mut Option<Vec<u8>>,
    seen: &mut HashSet<Vec<u8>>,
) -> Result<Option<Vec<Vec<Cell>>>, Issue> {
    let Some(at) = cursor.take() else { return Ok(None) };
    let command: &[u8] = if hash { b"HSCAN" } else { b"SSCAN" };
    let reply = session.call(&[command, key, &at, b"COUNT", SCAN_COUNT]).await?;
    let Some([next, items]) = reply.items() else { return Err(Issue::Failed) };
    let next = next.bytes().filter(|next| !next.is_empty() && next.iter().all(u8::is_ascii_digit)).ok_or(Issue::Failed)?;
    let mut rows = Vec::new();
    if hash {
        for (field, value) in pairs_of(items)? {
            let field = string(field)?;
            if seen.insert(field.clone()) {
                rows.push(vec![Cell::Bytes(field), Cell::Bytes(string(value)?)]);
            }
        }
    } else {
        for member in items.items().ok_or(Issue::Failed)? {
            let member = string(member)?;
            if seen.insert(member.clone()) {
                rows.push(vec![Cell::Bytes(member)]);
            }
        }
    }
    *cursor = (next != b"0").then(|| next.to_vec());
    Ok(Some(rows))
}

/// The checks every operation on one key makes before connecting: a kind read here, a database number and a name
/// that stands for exactly one key.
fn checked_key(object: &Object) -> Result<(u32, Vec<u8>, Kind), Issue> {
    let kind = Kind::from_name(&object.kind).ok_or(Issue::Failed)?;
    let database = database(&object.schema).ok_or(Issue::Failed)?;
    let key = key_bytes(&object.name).ok_or(Issue::Failed)?;
    Ok((database, key, kind))
}

/// Browse settings Redis can follow: a page number and nothing else. Redis cannot filter, sort or search a value on
/// the server, and the app does not offer it.
fn page_only(browse: Option<&Browse>) -> Result<u64, Issue> {
    let settings = browse::settings(browse)?.without_cursor()?;
    if !settings.filters.is_empty() || !settings.sorts.is_empty() || !settings.search.is_empty() || settings.time.is_some() {
        return Err(Issue::Failed);
    }
    Ok(settings.page)
}

/// `open-object`: one page of a key's value.
pub async fn open_object(source: &Source, object: &Object, browse: Option<&Browse>) -> Result<Grid, Issue> {
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    let page = page_only(browse)?;
    let (database, key, kind) = checked_key(object)?;
    let size = browse::PAGE_SIZE as u64;
    let skip = page.checked_mul(size).ok_or(Issue::Failed)?;
    // Strings and JSON documents are one row; hashes, sets and streams are read from their start.
    if matches!(kind, Kind::String | Kind::Json) && page != 0 || matches!(kind, Kind::Hash | Kind::Set | Kind::Stream) && skip > MAX_SKIP {
        return Err(Issue::Failed);
    }
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        session.select(database).await?;
        session.expect_kind(&key, kind).await?;
        let mut grid = Grid { columns: kind.column_names(), rows: Vec::new(), more_rows: false, hidden_columns: 0 };
        match kind {
            Kind::String => {
                let replies = session.pipeline(&[vec![&b"STRLEN"[..], &key], vec![&b"GETRANGE"[..], &key, b"0", PREVIEW_BYTES]]).await?;
                let [length, prefix] = <[Frame; 2]>::try_from(replies).map_err(|_| Issue::Failed)?;
                let (Frame::Integer(length), Some(prefix)) = (&length, prefix.bytes()) else {
                    return Err(match (length, prefix) {
                        (Frame::Error(text), _) | (_, Frame::Error(text)) => issue_for_error(&text),
                        _ => Issue::Failed,
                    });
                };
                grid.rows.push(vec![string_preview(prefix, *length)]);
            }
            Kind::Json => {
                let document = session.call(&[b"JSON.GET", &key]).await?;
                grid.rows.push(vec![bytes_value(&string(&document)?)]);
            }
            _ => {
                let rank = if matches!(kind, Kind::List | Kind::SortedSet) { i64::try_from(skip).map_err(|_| Issue::Failed)? } else { 0 };
                let mut walk = Walk::new(kind, rank).ok_or(Issue::Failed)?;
                let mut to_skip = if rank == 0 { skip } else { 0 };
                let mut rows: Vec<Vec<Cell>> = Vec::new();
                let mut calls = 0;
                while rows.len() <= browse::PAGE_SIZE {
                    calls += 1;
                    if calls > MAX_WALK_CALLS {
                        return Err(Issue::Failed);
                    }
                    let want = if to_skip > 0 { (to_skip as usize).min(CHUNK) } else { browse::PAGE_SIZE + 1 - rows.len() };
                    let Some(chunk) = walk.next(session, &key, want, true).await? else { break };
                    for row in chunk {
                        if to_skip > 0 {
                            to_skip -= 1;
                        } else {
                            rows.push(row);
                        }
                    }
                }
                grid.more_rows = rows.len() > browse::PAGE_SIZE;
                rows.truncate(browse::PAGE_SIZE);
                grid.rows = rows.iter().map(|row| row.iter().map(Cell::value).collect()).collect();
            }
        }
        Ok(grid)
    })
    .await
}

/// A string's cell from its first bytes and its length: text when the bytes read are UTF-8 (a character cut by the
/// read counts as text), else bytes. The preview says it was cut whenever the value is longer than what it shows.
fn string_preview(prefix: &[u8], length: i64) -> Value {
    let complete = usize::try_from(length).is_ok_and(|length| length == prefix.len());
    match std::str::from_utf8(prefix) {
        Ok(_) => values::bounded_text(prefix),
        Err(error) if !complete && error.error_len().is_none() => {
            let mut value = values::bounded_text(&prefix[..error.valid_up_to()]);
            if value.kind == "text" {
                // Only reachable for a prefix shorter than the cell preview, which a longer value never has.
                value.kind = "truncated";
                value.text.push('…');
            }
            value
        }
        Err(_) => values::binary_preview(prefix),
    }
}

/// Redis's own description of a key, which has no place in the relational sections of a structure.
#[derive(Debug, Serialize)]
pub struct Details {
    /// What `TYPE` answers (`zset`, `ReJSON-RL`, …).
    #[serde(rename = "type")]
    redis_type: String,
    /// `OBJECT ENCODING`, when the login may read it.
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding: Option<String>,
    /// `PTTL` in milliseconds; absent when the key does not expire.
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl_ms: Option<i64>,
    /// `MEMORY USAGE` in bytes, when the login may read it.
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_bytes: Option<i64>,
    /// The element count (bytes of a string); absent for a JSON document.
    #[serde(skip_serializing_if = "Option::is_none")]
    length: Option<i64>,
}

/// An optional detail: a value, or nothing when the login may not read it.
fn optional(reply: Frame) -> Result<Option<Frame>, Issue> {
    match reply {
        Frame::Error(text) if text.starts_with(b"NOPERM") => Ok(None),
        Frame::Error(text) => Err(issue_for_error(&text)),
        Frame::Null => Ok(None),
        reply => Ok(Some(reply)),
    }
}

/// `relation-structure`: the grid's columns and the key's type, encoding, expiry, memory and length.
pub async fn relation_structure(source: &Source, object: &Object) -> Result<Structure, Issue> {
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    let (database, key, kind) = checked_key(object)?;
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        session.select(database).await?;
        session.expect_kind(&key, kind).await?;
        let mut commands: Vec<Vec<&[u8]>> = vec![vec![b"OBJECT", b"ENCODING", &key], vec![b"PTTL", &key], vec![b"MEMORY", b"USAGE", &key]];
        if let Some(length) = kind.length_command() {
            commands.push(vec![length, &key]);
        }
        let mut replies = session.pipeline(&commands).await?.into_iter();
        let mut next = || replies.next().ok_or(Issue::Failed);
        let encoding = match optional(next()?)? {
            Some(reply) => Some(reply.text().ok_or(Issue::Failed)?.to_owned()),
            None => None,
        };
        let ttl_ms = match next()? {
            Frame::Integer(-1) => None,
            Frame::Integer(milliseconds) if milliseconds >= 0 => Some(milliseconds),
            // -2: the key is gone since its type was read.
            Frame::Error(text) => return Err(issue_for_error(&text)),
            _ => return Err(Issue::Failed),
        };
        let memory_bytes = match optional(next()?)? {
            Some(Frame::Integer(bytes)) => Some(bytes),
            Some(_) => return Err(Issue::Failed),
            None => None,
        };
        let length = match kind.length_command() {
            Some(_) => match next()? {
                Frame::Integer(length) => Some(length),
                Frame::Error(text) => return Err(issue_for_error(&text)),
                _ => return Err(Issue::Failed),
            },
            None => None,
        };
        let columns = kind
            .columns()
            .iter()
            .map(|(name, data_type)| StructureColumn {
                name: (*name).to_owned(),
                data_type: (*data_type).to_owned(),
                nullable: false,
                default: None,
                primary_key: 0,
                identity: false,
                generated: false,
                hidden: false,
            })
            .collect();
        Ok(Structure {
            relation: object.clone(),
            columns,
            constraints: Vec::new(),
            indexes: Vec::new(),
            definition: None,
            columns_truncated: false,
            constraints_truncated: false,
            indexes_truncated: false,
            timescale: None,
            clickhouse: None,
            redis: Some(Details { redis_type: kind.redis_type().to_owned(), encoding, ttl_ms, memory_bytes, length }),
            mongodb: None,
        })
    })
    .await
}

/// A console line's arguments and the name `COMMAND INFO` knows it by, checked before any traffic.
fn console_command(line: &str) -> Result<(Vec<Vec<u8>>, String), Issue> {
    let refused = |refusal| match refusal {
        Refusal::Syntax => Issue::SyntaxError,
        Refusal::NotAllowed => Issue::RedisCommandRefused,
    };
    let arguments = command::split(line).map_err(refused)?;
    let name = command::allowed(&arguments).map_err(refused)?;
    Ok((arguments, name))
}

/// A console reply as rows: an array or set as `index, value`, a map as `key, value`, anything else as one `value`.
/// At most `limit` rows, and whether there were more. Nested values are text, cut for the grid with `cut`.
fn console_rows(reply: &Frame, limit: usize, cut: bool) -> Result<(Vec<String>, Vec<Vec<Cell>>, bool), Issue> {
    let render = if cut { CELL_RENDER } else { EXPORT_RENDER };
    let cell = |frame: &Frame| Cell::of(frame, render, cut).ok_or(Issue::Failed);
    let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
    Ok(match reply {
        Frame::Map(pairs) => {
            let rows = pairs.iter().take(limit).map(|(key, value)| Ok(vec![cell(key)?, cell(value)?])).collect::<Result<Vec<_>, Issue>>()?;
            (names(&["key", "value"]), rows, pairs.len() > limit)
        }
        Frame::Array(items) | Frame::Set(items) | Frame::Push(items) => {
            let rows = items
                .iter()
                .take(limit)
                .enumerate()
                .map(|(index, item)| Ok(vec![Cell::Integer(index as i64), cell(item)?]))
                .collect::<Result<Vec<_>, Issue>>()?;
            (names(&["index", "value"]), rows, items.len() > limit)
        }
        scalar => (names(&["value"]), vec![vec![cell(scalar)?]], false),
    })
}

/// `query`: one console command line, as a grid of at most 200 rows within the grid's byte limit. Redis has no
/// parameters, no plan and no statement at a cursor.
pub async fn run_query(source: &Source, request: &crate::postgres::QueryText<'_>, plan: bool) -> Result<crate::postgres::Answer, Issue> {
    use crate::postgres::{Answer, MAX_SQL_BYTES, QUERY_GRID_BYTES, QUERY_ROW_LIMIT};
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    if plan || request.cursor.is_some() || request.span.is_some() || request.parameters.is_some() || request.sql.len() > MAX_SQL_BYTES {
        return Err(Issue::Failed);
    }
    let (arguments, name) = console_command(request.sql)?;
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let started = std::time::Instant::now();
        let reply = session.console(&arguments, &name).await?;
        let elapsed_ms = started.elapsed().as_millis();
        let (columns, rows, more) = console_rows(&reply, QUERY_ROW_LIMIT, true)?;
        let mut grid = Grid { columns, rows: Vec::new(), more_rows: more, hidden_columns: 0 };
        let mut remaining = QUERY_GRID_BYTES.checked_sub(crate::json::go_encoded_len(&grid)).ok_or(Issue::Failed)?;
        for row in rows {
            let cells: Vec<Value> = row.iter().map(Cell::value).collect();
            let cost = crate::json::go_encoded_len(&cells) + usize::from(!grid.rows.is_empty());
            if cost > remaining {
                grid.more_rows = true;
                break;
            }
            remaining -= cost;
            grid.rows.push(cells);
        }
        Ok(Answer::Preview { grid, elapsed_ms, span: None })
    })
    .await
}

/// Rows written to an export in its format.
struct Writer {
    format: Format,
    /// The JSON Lines keys, `"name":` each.
    keys: Vec<String>,
    count: u32,
}

impl Writer {
    /// Start an export with its header (CSV) or keys (JSON Lines). The column names are the driver's own.
    fn start(format: Format, columns: &[String], frames: &mut Frames) -> Result<Self, Issue> {
        let keys = match format {
            Format::Csv => {
                frames.push(&export::csv_record(columns))?;
                Vec::new()
            }
            Format::Jsonl => {
                columns.iter().map(|name| Ok(format!("{}:", crate::json::go_encode(name).map_err(|_| Issue::Failed)?))).collect::<Result<_, Issue>>()?
            }
        };
        Ok(Self { format, keys, count: 0 })
    }

    /// Write one row; more rows than an export holds fail it.
    async fn row(&mut self, cells: &[Cell], frames: &mut Frames) -> Result<(), Issue> {
        if self.count == export::MAX_ROWS {
            return Err(Issue::Failed);
        }
        match self.format {
            Format::Csv => {
                let fields = cells.iter().map(csv_cell).collect::<Result<Vec<_>, Issue>>()?;
                frames.push(&export::csv_record(&fields))?;
            }
            Format::Jsonl => {
                let mut line = String::from("{");
                for (index, cell) in cells.iter().enumerate() {
                    if index > 0 {
                        line.push(',');
                    }
                    line.push_str(self.keys.get(index).ok_or(Issue::Failed)?);
                    json_value(&mut line, cell)?;
                }
                line.push_str("}\n");
                frames.push(line.as_bytes())?;
            }
        }
        self.count += 1;
        frames.flush(false).await
    }
}

/// A CSV cell in the export dialect (`\N` for NULL), protected from spreadsheet formulas. Bytes that are not UTF-8
/// have no CSV form, as PostgreSQL's `bytea` has none.
fn csv_cell(cell: &Cell) -> Result<String, Issue> {
    let text = |text: &str| if export::formula(text) { export::csv_text(&format!("'{text}")) } else { export::csv_text(text) };
    match cell {
        Cell::Null => Ok("\\N".to_owned()),
        Cell::Bytes(bytes) => text(std::str::from_utf8(bytes).map_err(|_| Issue::Failed)?),
        Cell::Integer(value) => export::csv_text(&value.to_string()),
        Cell::Number(number) => export::csv_text(number),
        Cell::Bool(value) => export::csv_text(if *value { "true" } else { "false" }),
        Cell::Text(value) => text(value),
    }
}

/// A JSON Lines value: integers as numbers, doubles as their exact text in a string (`inf` has no JSON number), text
/// as a string, bytes that are not UTF-8 as `$binary`.
fn json_value(line: &mut String, cell: &Cell) -> Result<(), Issue> {
    let encode = |text: &str| crate::json::go_encode(text).map_err(|_| Issue::Failed);
    match cell {
        Cell::Null => line.push_str("null"),
        Cell::Bytes(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => line.push_str(&encode(text)?),
            Err(_) => {
                use base64::Engine;
                line.push_str("{\"$binary\":\"");
                line.push_str(&base64::engine::general_purpose::STANDARD.encode(bytes));
                line.push_str("\"}");
            }
        },
        Cell::Integer(value) => line.push_str(&value.to_string()),
        Cell::Number(text) | Cell::Text(text) => line.push_str(&encode(text)?),
        Cell::Bool(value) => line.push_str(if *value { "true" } else { "false" }),
    }
    Ok(())
}

/// What an export reads.
enum Target {
    Console(Vec<Vec<u8>>, String),
    Key(u32, Vec<u8>, Kind),
}

/// `native-export-csv` and `native-export-jsonl`: a console command's whole result (the command runs again), or a
/// key's whole value with full values rather than previews, at most [`export::MAX_ROWS`] rows.
pub async fn export(source: &Source, format: Format, rows: Rows<'_>) -> Result<(), export::Exit> {
    Client::new(source, export::BUDGET)?;
    let target = match rows {
        Rows::Query { sql, parameters } => {
            if parameters.is_some() || !export::sql_size_valid(sql) {
                return Err(export::Exit::Failure);
            }
            let (arguments, name) = console_command(sql)?;
            Target::Console(arguments, name)
        }
        Rows::Relation { object, browse } => {
            // An export starts at the first row, with no rules.
            if page_only(browse)? != 0 {
                return Err(export::Exit::Failure);
            }
            let (database, key, kind) = checked_key(object)?;
            Target::Key(database, key, kind)
        }
    };
    let mut frames = Frames::default();
    let count = with_session(source, export::BUDGET, async |session| {
        let writer = match target {
            Target::Console(arguments, name) => {
                let reply = session.console(&arguments, &name).await?;
                let (columns, rows, more) = console_rows(&reply, export::MAX_ROWS as usize, false)?;
                if more {
                    return Err(Issue::Failed);
                }
                let mut writer = Writer::start(format, &columns, &mut frames)?;
                for row in rows {
                    writer.row(&row, &mut frames).await?;
                }
                writer
            }
            Target::Key(database, key, kind) => {
                session.select(database).await?;
                session.expect_kind(&key, kind).await?;
                let mut writer = Writer::start(format, &kind.column_names(), &mut frames)?;
                match kind {
                    Kind::String => {
                        let value = session.call(&[b"GET", &key]).await?;
                        writer.row(&[Cell::Bytes(string(&value)?)], &mut frames).await?;
                    }
                    Kind::Json => {
                        let value = session.call(&[b"JSON.GET", &key]).await?;
                        writer.row(&[Cell::Bytes(string(&value)?)], &mut frames).await?;
                    }
                    _ => {
                        let mut walk = Walk::new(kind, 0).ok_or(Issue::Failed)?;
                        let mut calls = 0;
                        while let Some(chunk) = walk.next(session, &key, CHUNK, false).await? {
                            calls += 1;
                            if calls > MAX_WALK_CALLS {
                                return Err(Issue::Failed);
                            }
                            for row in chunk {
                                writer.row(&row, &mut frames).await?;
                            }
                        }
                    }
                }
                writer
            }
        };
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
        let mut value =
            serde_json::json!({"engine": "redis", "host": "127.0.0.1", "port": 6379, "database": "0", "user": "default", "password": "p", "read_only": true});
        edit(&mut value);
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn only_read_only_direct_connections_are_read() {
        assert!(valid_source(&source(|_| {})));
        assert!(Client::new(&source(|_| {}), DEFAULT_OPERATION_TIMEOUT).is_ok());
        for edit in [
            (|value: &mut serde_json::Value| value["read_only"] = false.into()) as fn(&mut serde_json::Value),
            |value| value["engine"] = "postgres".into(),
            |value| value["ssh_bastion"] = "jump".into(),
            |value| value["client_certificate_pem"] = "x".into(),
            |value| value["local_plaintext"] = true.into(),
            |value| value["mysql_session_time_zone"] = "+00:00".into(),
        ] {
            assert!(!valid_source(&source(edit)));
        }
        // A database that is not a number, a missing user, a list of hosts: refused before any traffic.
        for edit in [
            (|value: &mut serde_json::Value| value["database"] = "app".into()) as fn(&mut serde_json::Value),
            |value| value["database"] = "01".into(),
            |value| value["database"] = "-1".into(),
            |value| value["database"] = "2147483648".into(),
            |value| value["database"] = "".into(),
            |value| value["user"] = "".into(),
            |value| value["host"] = "a,b".into(),
            |value| value["port"] = 0.into(),
        ] {
            assert_eq!(Client::new(&source(edit), DEFAULT_OPERATION_TIMEOUT).err(), Some(Issue::Failed));
        }
        assert_eq!(database("2147483647"), Some(2_147_483_647));
        assert_eq!(database("15"), Some(15));
    }

    #[test]
    fn versions_and_modes_are_gated() {
        for (server, version) in [("redis", "7.2.0"), ("redis", "7.4.2"), ("redis", "8.0.0"), ("redis", "8.12.2"), ("valkey", "8.0.1"), ("valkey", "8.1.0")] {
            assert!(supported(server, version), "{server} {version}");
        }
        for (server, version) in [
            ("redis", "7.0.15"),
            ("redis", "6.2.14"),
            ("redis", "9.0.0"),
            ("valkey", "7.2.5"),
            ("valkey", "9.0.0"),
            ("keydb", "8.0.0"),
            ("redis", "8"),
            ("redis", "x.y"),
        ] {
            assert!(!supported(server, version), "{server} {version}");
        }
        let hello = |server: &str, version: &str, mode: &str| {
            Frame::Map(vec![
                (Frame::Bulk(b"server".to_vec()), Frame::Bulk(server.as_bytes().to_vec())),
                (Frame::Bulk(b"version".to_vec()), Frame::Bulk(version.as_bytes().to_vec())),
                (Frame::Bulk(b"proto".to_vec()), Frame::Integer(3)),
                (Frame::Bulk(b"mode".to_vec()), Frame::Bulk(mode.as_bytes().to_vec())),
            ])
        };
        assert_eq!(check_hello(&hello("redis", "8.12.2", "standalone")), Ok(()));
        assert_eq!(check_hello(&hello("redis", "8.12.2", "cluster")), Err(Issue::UnsupportedRedisServer));
        assert_eq!(check_hello(&hello("redis", "8.12.2", "sentinel")), Err(Issue::UnsupportedRedisServer));
        assert_eq!(check_hello(&hello("redis", "6.2.0", "standalone")), Err(Issue::UnsupportedRedisServer));
        assert_eq!(check_hello(&Frame::Error(b"NOPROTO unsupported protocol version".to_vec())), Err(Issue::UnsupportedRedisServer));
        assert_eq!(check_hello(&Frame::Error(b"WRONGPASS invalid username-password pair".to_vec())), Err(Issue::AuthenticationFailed));
        assert_eq!(check_hello(&Frame::Array(Vec::new())), Err(Issue::NotRedis));
        assert_eq!(check_hello(&Frame::Map(Vec::new())), Err(Issue::NotRedis));
    }

    #[test]
    fn errors_map_by_their_code_only() {
        for (text, issue) in [
            (&b"NOAUTH Authentication required."[..], Issue::AuthenticationFailed),
            (b"WRONGPASS invalid username-password pair or user is disabled.", Issue::AuthenticationFailed),
            (b"NOPERM User r has no permissions to run the 'get' command", Issue::PermissionDenied),
            (b"READONLY You can't write against a read only replica.", Issue::PermissionDenied),
            (b"LOADING Redis is loading the dataset in memory", Issue::ConnectionFailed),
            (b"MASTERDOWN Link with MASTER is down", Issue::ConnectionFailed),
            (b"ERR syntax error", Issue::SyntaxError),
            (b"ERR wrong number of arguments for 'get' command", Issue::SyntaxError),
            (b"WRONGTYPE Operation against a key holding the wrong kind of value", Issue::Failed),
            (b"BUSY Redis is busy running a script.", Issue::Failed),
            (b"ERR value is not an integer or out of range", Issue::Failed),
            (b"", Issue::Failed),
        ] {
            assert_eq!(issue_for_error(text), issue, "{}", String::from_utf8_lossy(text));
        }
    }

    #[test]
    fn key_names_escape_one_to_one() {
        for (key, name) in [
            (&b"user:1"[..], "user:1"),
            ("şema:ürün".as_bytes(), "şema:ürün"),
            (b"a b.c", "a b.c"),
            (b"back\\slash", "back\\\\slash"),
            (b"\xff\x00\x01", "\\xff\\x00\\x01"),
            (b"line\nbreak\t", "line\\x0abreak\\x09"),
            ("zero\u{200b}width".as_bytes(), "zero\\xe2\\x80\\x8bwidth"),
            (b"\\x41", "\\\\x41"),
        ] {
            assert_eq!(key_name(key).as_deref(), Some(name), "{key:?}");
            assert_eq!(key_bytes(name).as_deref(), Some(key), "{name}");
        }
        assert_eq!(key_name(b""), None);
        assert_eq!(key_name(&[b'a'; NAME_BYTES]).map(|name| name.len()), Some(NAME_BYTES));
        assert_eq!(key_name(&[b'a'; NAME_BYTES + 1]), None);
        assert_eq!(key_name(&[0xff; 200]), None, "escaping makes it too long");
        // Only the canonical name of a key is accepted.
        for name in ["\\x41", "\\xFF", "\\x4", "\\q", "trailing\\", "\\x0g", "", "\u{1}"] {
            assert_eq!(key_bytes(name), None, "{name:?}");
        }
    }

    #[test]
    fn search_text_is_a_literal_glob() {
        assert_eq!(search_pattern("user"), b"*user*");
        assert_eq!(search_pattern("a*b?c[d]e\\f"), b"*a\\*b\\?c\\[d\\]e\\\\f*".to_vec());
    }

    #[test]
    fn values_render_as_text_and_previews() {
        let mut text = String::new();
        let nested = Frame::Array(vec![
            Frame::Bulk(b"a\"b".to_vec()),
            Frame::Integer(-1),
            Frame::Double("1.5".into()),
            Frame::Null,
            Frame::Map(vec![(Frame::Simple(b"k".to_vec()), Frame::Bulk(vec![0xff, b'\n']))]),
            Frame::Error(b"ERR secret".to_vec()),
            Frame::Set(vec![Frame::Boolean(true)]),
        ]);
        assert!(render(&nested, &mut text, 1024));
        assert_eq!(text, r#"["a\"b", -1, 1.5, (nil), {"k": "\xff\n"}, (error), [true]]"#);
        let long = Frame::Array((0..100).map(|index| Frame::Integer(index)).collect());
        let mut cut = String::new();
        assert!(!render(&long, &mut cut, 32));
        assert!(cut.ends_with('…') && cut.len() <= 32 + '…'.len_utf8(), "{cut}");
        assert_eq!(Cell::of(&long, 32, false), None);
        assert!(matches!(Cell::of(&long, 32, true), Some(Cell::Text(_))));
        // A string longer than the preview is cut, as text or as bytes.
        assert_eq!(string_preview(b"short", 5), Value { kind: "text", text: "short".into() });
        assert_eq!(string_preview(&[b'a'; 256], 10_000).kind, "truncated");
        let mut cut_char = vec![b'a'; 254];
        cut_char.push(0xc3);
        assert_eq!(string_preview(&cut_char, 10_000).kind, "truncated");
        assert_eq!(string_preview(&[0xff, 0, 1], 3), Value { kind: "blob", text: "ff0001".into() });
        assert_eq!(string_preview(&[0xff; 256], 10_000).text.chars().last(), Some('…'));
        assert_eq!(Cell::Bytes(vec![0xff]).value().kind, "blob");
        assert_eq!(Cell::Number("inf".into()).value().text, "inf");
    }

    #[test]
    fn console_replies_become_rows() {
        let bulk = |text: &str| Frame::Bulk(text.as_bytes().to_vec());
        let (columns, rows, more) = console_rows(&Frame::Map(vec![(bulk("a"), bulk("1")), (bulk("b"), Frame::Integer(2))]), 200, true).unwrap();
        assert_eq!((columns, rows.len(), more), (vec!["key".to_owned(), "value".to_owned()], 2, false));
        let (columns, rows, more) = console_rows(&Frame::Array(vec![bulk("x"); 3]), 2, true).unwrap();
        assert_eq!((columns.as_slice(), rows.len(), more), (&["index".to_owned(), "value".to_owned()][..], 2, true));
        assert_eq!(rows[1][0], Cell::Integer(1));
        let (columns, rows, _) = console_rows(&Frame::Null, 200, true).unwrap();
        assert_eq!((columns, rows), (vec!["value".to_owned()], vec![vec![Cell::Null]]));
        // SCAN's reply: the cursor and the keys, the keys as nested text.
        let (_, rows, _) = console_rows(&Frame::Array(vec![bulk("0"), Frame::Array(vec![bulk("k1"), bulk("k2")])]), 200, true).unwrap();
        assert_eq!(rows[1][1], Cell::Text(r#"["k1", "k2"]"#.into()));
        assert_eq!(console_command("GET k").unwrap().1, "get");
        assert_eq!(console_command("SET k v").err(), Some(Issue::RedisCommandRefused));
        assert_eq!(console_command("GET \"k").err(), Some(Issue::SyntaxError));
    }

    #[test]
    fn exports_write_exact_values() {
        assert_eq!(csv_cell(&Cell::Bytes(b"=1+2".to_vec())).unwrap(), "'=1+2");
        assert_eq!(csv_cell(&Cell::Bytes(Vec::new())).unwrap(), "\\E");
        assert_eq!(csv_cell(&Cell::Null).unwrap(), "\\N");
        assert_eq!(csv_cell(&Cell::Bytes(vec![0xff])), Err(Issue::Failed));
        assert_eq!(csv_cell(&Cell::Number("0.10000000000000001".into())).unwrap(), "0.10000000000000001");
        let mut line = String::new();
        for cell in [Cell::Bytes(vec![0xff, 0]), Cell::Integer(7), Cell::Number("inf".into()), Cell::Null, Cell::Bytes("ç".as_bytes().to_vec())] {
            json_value(&mut line, &cell).unwrap();
            line.push(' ');
        }
        assert_eq!(line, "{\"$binary\":\"/wA=\"} 7 \"inf\" null \"ç\" ");
    }

    #[test]
    fn browse_settings_are_page_numbers_only() {
        let parse = |json: &str| serde_json::from_str::<Browse>(json).unwrap();
        assert_eq!(page_only(None), Ok(0));
        assert_eq!(page_only(Some(&parse(r#"{"filters":[],"sorts":[],"page":3}"#))), Ok(3));
        for json in [
            r#"{"filters":[{"column":"value","value":"x"}],"sorts":[],"page":0}"#,
            r#"{"filters":[],"sorts":[{"column":"value","descending":true}],"page":0}"#,
            r#"{"filters":[],"sorts":[],"page":0,"search":"x"}"#,
            r#"{"filters":[],"sorts":[],"page":-1}"#,
        ] {
            assert_eq!(page_only(Some(&parse(json))), Err(Issue::Failed), "{json}");
        }
        assert!(checked_key(&Object { schema: "0".into(), name: "k".into(), kind: "table".into() }).is_err());
        assert!(checked_key(&Object { schema: "x".into(), name: "k".into(), kind: "hash".into() }).is_err());
        assert!(checked_key(&Object { schema: "0".into(), name: "\\x41".into(), kind: "hash".into() }).is_err());
        assert!(checked_key(&Object { schema: "0".into(), name: "k".into(), kind: "sorted set".into() }).is_ok());
    }
}
