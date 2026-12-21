//! The MySQL and MariaDB client protocol: the part of go-sql-driver v1.10.2 (`packets.go`, `auth.go`,
//! `connection.go`, `connector.go`, `rows.go`) that the Go driver uses, with its capability flags, connection
//! attributes, authentication plugins and result handling, over the driver's own verified TLS.
//!
//! The Go configuration (`connectWithOptions`): `ClientFoundRows`, a `program_name` attribute, a 5 second dial
//! timeout, read and write timeouts of the operation's budget, TLS always, and `MaxAllowedPacket` left at the
//! go-sql-driver default of 64 MiB, so no `@@max_allowed_packet` query is sent.

use std::sync::Arc;
use std::time::Duration;

use sha1::Sha1;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::issue::Issue;
use crate::source::Source;

/// `maxPacketSize`.
const MAX_PACKET: usize = (1 << 24) - 1;
/// `defaultMaxAllowedPacket`: the largest packet the driver writes.
const MAX_ALLOWED_PACKET: usize = 64 << 20;
/// `defaultCollationID`: utf8mb4_general_ci.
const COLLATION: u8 = 45;
/// `cfg.Timeout`: the dial.
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
/// `connectionApplicationName`.
const PROGRAM_NAME: &str = "Dataflect Database Manager";

const OK: u8 = 0x00;
const AUTH_MORE_DATA: u8 = 0x01;
const LOCAL_IN_FILE: u8 = 0xfb;
const EOF: u8 = 0xfe;
const ERR: u8 = 0xff;

const COM_QUIT: u8 = 1;
const COM_QUERY: u8 = 3;
const COM_PING: u8 = 14;
const COM_STMT_PREPARE: u8 = 0x16;
const COM_STMT_EXECUTE: u8 = 0x17;
const COM_STMT_CLOSE: u8 = 0x19;

/// Column types (`fieldType`).
pub(crate) mod field {
    pub(crate) const DECIMAL: u8 = 0;
    pub(crate) const TINY: u8 = 1;
    pub(crate) const SHORT: u8 = 2;
    pub(crate) const LONG: u8 = 3;
    pub(crate) const FLOAT: u8 = 4;
    pub(crate) const DOUBLE: u8 = 5;
    pub(crate) const NULL: u8 = 6;
    pub(crate) const TIMESTAMP: u8 = 7;
    pub(crate) const LONG_LONG: u8 = 8;
    pub(crate) const INT24: u8 = 9;
    pub(crate) const DATE: u8 = 10;
    pub(crate) const TIME: u8 = 11;
    pub(crate) const DATETIME: u8 = 12;
    pub(crate) const YEAR: u8 = 13;
    pub(crate) const NEW_DATE: u8 = 14;
    pub(crate) const VARCHAR: u8 = 15;
    pub(crate) const BIT: u8 = 16;
    pub(crate) const VECTOR: u8 = 0xf2;
    pub(crate) const JSON: u8 = 0xf5;
    pub(crate) const NEW_DECIMAL: u8 = 0xf6;
    pub(crate) const ENUM: u8 = 0xf7;
    pub(crate) const SET: u8 = 0xf8;
    pub(crate) const TINY_BLOB: u8 = 0xf9;
    pub(crate) const MEDIUM_BLOB: u8 = 0xfa;
    pub(crate) const LONG_BLOB: u8 = 0xfb;
    pub(crate) const BLOB: u8 = 0xfc;
    pub(crate) const VAR_STRING: u8 = 0xfd;
    pub(crate) const STRING: u8 = 0xfe;
    pub(crate) const GEOMETRY: u8 = 0xff;
}

/// `flagUnsigned`, `flagEnum` and `flagSet`.
pub(crate) const FLAG_UNSIGNED: u16 = 1 << 5;
const FLAG_ENUM: u16 = 1 << 8;
const FLAG_SET: u16 = 1 << 11;
/// `binaryCollationID`.
const BINARY_COLLATION: u16 = 63;

const CLIENT_MYSQL: u32 = 1;
const CLIENT_FOUND_ROWS: u32 = 1 << 1;
const CLIENT_LONG_FLAG: u32 = 1 << 2;
const CLIENT_CONNECT_WITH_DB: u32 = 1 << 3;
const CLIENT_LOCAL_FILES: u32 = 1 << 7;
const CLIENT_PROTOCOL_41: u32 = 1 << 9;
const CLIENT_SSL: u32 = 1 << 11;
const CLIENT_TRANSACTIONS: u32 = 1 << 13;
const CLIENT_SECURE_CONN: u32 = 1 << 15;
const CLIENT_MULTI_RESULTS: u32 = 1 << 17;
const CLIENT_PLUGIN_AUTH: u32 = 1 << 19;
const CLIENT_CONNECT_ATTRS: u32 = 1 << 20;
const CLIENT_PLUGIN_AUTH_LENENC_DATA: u32 = 1 << 21;
const CLIENT_DEPRECATE_EOF: u32 = 1 << 24;
/// MariaDB's `MARIADB_CLIENT_CACHE_METADATA` extended capability.
const CLIENT_CACHE_METADATA: u32 = 1 << 4;

const STATUS_MORE_RESULTS: u16 = 0x0008;

const CACHING_SHA2_FAST_AUTH_SUCCESS: u8 = 3;
const CACHING_SHA2_PERFORM_FULL_AUTH: u8 = 4;

/// Why a MySQL call failed, as the Go driver's errors classify for `nativeReadIssueCode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Error {
    /// A server error packet (`MySQLError`).
    Server { number: u16, state: String, message: String },
    /// `ErrInvalidConn`, a broken read or write, or an unexpected end of the stream.
    Connection,
    /// `ErrNoTLS`, or TLS itself failed: setup, verification or the handshake.
    Tls,
    /// The operation's budget ran out.
    Timeout,
    /// Any other error, such as a malformed packet or an unsupported plugin.
    Failed,
    /// The SSH bastion could not start, or its forwarding ended before the database answered (`sshIssue`).
    Ssh(crate::ssh::SshIssue),
}

impl Error {
    /// `nativeReadIssueCode` for a go-sql-driver error.
    pub(crate) fn issue(&self) -> Issue {
        match self {
            Self::Ssh(ssh) => Issue::Ssh(*ssh),
            Self::Server { number, .. } => match number {
                1045 | 1698 => Issue::AuthenticationFailed,
                1044 | 1142 | 1143 | 1227 | 1370 => Issue::PermissionDenied,
                1064 | 1149 => Issue::SyntaxError,
                3159 => Issue::TlsFailed,
                1042 | 1043 | 1049 | 1053 => Issue::ConnectionFailed,
                // `mysqlStatementTimedOut`: MySQL's max_execution_time and MariaDB's max_statement_time.
                3024 | 1969 => Issue::Timeout,
                _ => Issue::Failed,
            },
            Self::Connection => Issue::ConnectionFailed,
            Self::Tls => Issue::TlsFailed,
            Self::Timeout => Issue::Timeout,
            Self::Failed => Issue::Failed,
        }
    }

    fn io(error: &std::io::Error) -> Self {
        if error.get_ref().is_some_and(|inner| inner.is::<rustls::Error>()) { Self::Tls } else { Self::Connection }
    }
}

impl From<Error> for Issue {
    fn from(error: Error) -> Self {
        error.issue()
    }
}

/// The connection's byte stream: TCP before TLS, then TLS.
trait Transport: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Transport for T {}

/// A column of a result set (`mysqlField`). The query operations read its type, flags and collation.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(crate) struct Column {
    pub(crate) name: String,
    pub(crate) charset: u16,
    pub(crate) length: u32,
    pub(crate) field_type: u8,
    pub(crate) flags: u16,
    pub(crate) decimals: u8,
}

/// One text-protocol row: each value as the server sent it, or `None` for NULL.
pub(crate) type Row = Vec<Option<Vec<u8>>>;

/// A value of a binary-protocol row, as go-sql-driver hands it to database/sql (`driver.Value`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Null,
    Int(i64),
    Float32(f32),
    Float64(f64),
    /// Text and binary strings, decimals, and the dates and times go-sql-driver writes as text.
    Bytes(Vec<u8>),
}

/// A prepared statement (`mysqlStmt`).
pub(crate) struct Statement {
    id: u32,
    params: usize,
    /// The columns read at prepare time when MariaDB may skip them at execution.
    columns: Vec<Column>,
}

/// An open connection (`mysqlConn`).
pub(crate) struct Conn {
    stream: Box<dyn Transport>,
    buffer: Vec<u8>,
    start: usize,
    sequence: u8,
    capabilities: u32,
    ext_capabilities: u32,
    status: u16,
    /// The affected rows of the last OK packet (`mysqlResult.affectedRows`); with `CLIENT_FOUND_ROWS`, the matched
    /// rows of an UPDATE.
    affected_rows: u64,
    /// `ReadTimeout` and `WriteTimeout`.
    timeout: Duration,
    password: String,
    closed: bool,
}

/// The checked TLS settings of a connection, before any network traffic (`tlsSettings`).
pub(crate) struct Settings {
    config: Arc<rustls::ClientConfig>,
    name: rustls::pki_types::ServerName<'static>,
    identity: Option<Arc<crate::identity::Presenter>>,
    bastion: Option<crate::ssh::Bastion>,
}

/// Check a connection's settings as `connectWithOptions` does before dialing.
pub(crate) fn settings(source: &Source) -> Result<Settings, Issue> {
    // As for PostgreSQL: the bastion, the server's name and address, then TLS.
    let bastion = crate::ssh::Bastion::configure(source).map_err(Issue::Ssh)?;
    if !source.complete() || !crate::source::valid_server_host(&source.host) {
        return Err(Issue::Failed);
    }
    let identity = if source.has_client_identity() {
        let chain = source.client_certificate_pem.as_deref().unwrap_or_default();
        let key = source.client_private_key_pem.as_deref().unwrap_or_default();
        Some(crate::identity::Presenter::new(crate::identity::Identity::new(chain, key).map_err(|_| Issue::TlsFailed)?))
    } else {
        None
    };
    let config = crate::tls::client_config(source.ca_bundle(), identity.clone()).map_err(|_| Issue::TlsFailed)?;
    let name = crate::tls::server_name(&source.host).map_err(|_| Issue::TlsFailed)?;
    Ok(Settings { config, name, identity, bastion })
}

/// `encodeConnectionAttributes`: go-sql-driver's own attributes, then `program_name`.
fn connection_attributes(host: &str) -> Vec<u8> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        "x86" => "386",
        other => other,
    };
    let mut attributes = Vec::new();
    for (key, value) in [
        ("_client_name", "Go-MySQL-Driver"),
        ("_os", os),
        ("_platform", arch),
        ("_pid", &std::process::id().to_string()),
        ("_server_host", host),
        ("program_name", PROGRAM_NAME),
    ] {
        if key == "_server_host" && value.is_empty() {
            continue;
        }
        append_lenenc_string(&mut attributes, key.as_bytes());
        append_lenenc_string(&mut attributes, value.as_bytes());
    }
    attributes
}

fn append_lenenc_int(data: &mut Vec<u8>, value: u64) {
    match value {
        0..=250 => data.push(value as u8),
        251..=0xffff => {
            data.push(0xfc);
            data.extend_from_slice(&(value as u16).to_le_bytes());
        }
        0x1_0000..=0xff_ffff => {
            data.push(0xfd);
            data.extend_from_slice(&(value as u32).to_le_bytes()[..3]);
        }
        _ => {
            data.push(0xfe);
            data.extend_from_slice(&value.to_le_bytes());
        }
    }
}

fn append_lenenc_string(data: &mut Vec<u8>, value: &[u8]) {
    append_lenenc_int(data, value.len() as u64);
    data.extend_from_slice(value);
}

/// `readLengthEncodedInteger`: the value, whether it is NULL, and its size.
fn read_lenenc_int(data: &[u8]) -> (u64, bool, usize) {
    // See issue #349 of go-sql-driver: an empty input reads as zero.
    let Some(&first) = data.first() else { return (0, true, 1) };
    let take = |count: usize| -> u64 {
        let mut value = 0u64;
        for (index, byte) in data.iter().skip(1).take(count).enumerate() {
            value |= u64::from(*byte) << (8 * index);
        }
        value
    };
    match first {
        0xfb => (0, true, 1),
        0xfc => (take(2), false, 3),
        0xfd => (take(3), false, 4),
        0xfe => (take(8), false, 9),
        value => (u64::from(value), false, 1),
    }
}

/// `readLengthEncodedString`: the bytes, whether they are NULL, and the size read.
fn read_lenenc_string(data: &[u8]) -> Result<(Option<&[u8]>, usize), Error> {
    let (length, null, size) = read_lenenc_int(data);
    if null {
        return Ok((None, size));
    }
    let end = size.checked_add(usize::try_from(length).map_err(|_| Error::Failed)?).ok_or(Error::Failed)?;
    // `io.EOF` in go-sql-driver: a row shorter than its columns.
    let value = data.get(size..end).ok_or(Error::Connection)?;
    Ok((Some(value), end))
}

/// `scramblePassword`: mysql_native_password.
fn scramble_native(scramble: &[u8], password: &str) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    let stage1 = Sha1::digest(password.as_bytes());
    let hash = Sha1::digest(stage1);
    let mut outer = Sha1::new();
    outer.update(scramble);
    outer.update(hash);
    let mut result = outer.finalize().to_vec();
    for (byte, stage) in result.iter_mut().zip(stage1.iter()) {
        *byte ^= stage;
    }
    result
}

/// `scrambleSHA256Password`: caching_sha2_password.
fn scramble_sha256(scramble: &[u8], password: &str) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    let message1 = Sha256::digest(password.as_bytes());
    let message1_hash = Sha256::digest(message1);
    let mut second = Sha256::new();
    second.update(message1_hash);
    second.update(scramble);
    let message2 = second.finalize();
    message1.iter().zip(message2.iter()).map(|(left, right)| left ^ right).collect()
}

/// `authEd25519`: MariaDB's client_ed25519, an Ed25519 signature of the scramble whose key is derived from
/// SHA-512 of the password rather than from a 32 byte seed.
fn sign_ed25519(scramble: &[u8], password: &str) -> Vec<u8> {
    use curve25519_dalek::{EdwardsPoint, Scalar};
    use sha2::Sha512;
    let hash = Sha512::digest(password.as_bytes());
    let mut lower = [0u8; 32];
    lower.copy_from_slice(&hash[..32]);
    let secret = Scalar::from_bytes_mod_order(curve25519_dalek::scalar::clamp_integer(lower));
    let public = EdwardsPoint::mul_base(&secret).compress();
    let wide = |parts: &[&[u8]]| {
        let mut digest = Sha512::new();
        for part in parts {
            digest.update(part);
        }
        let mut bytes = [0u8; 64];
        bytes.copy_from_slice(&digest.finalize());
        Scalar::from_bytes_mod_order_wide(&bytes)
    };
    let nonce = wide(&[&hash[32..], scramble]);
    let commitment = EdwardsPoint::mul_base(&nonce).compress();
    let challenge = wide(&[commitment.as_bytes(), public.as_bytes(), scramble]);
    let signature = challenge * secret + nonce;
    let mut result = commitment.as_bytes().to_vec();
    result.extend_from_slice(signature.as_bytes());
    result
}

/// The password as the cleartext plugins send it, inside TLS.
fn cleartext(password: &str) -> Vec<u8> {
    let mut data = password.as_bytes().to_vec();
    data.push(0);
    data
}

impl Conn {
    /// `connector.Connect`: dial, read the handshake, switch to TLS, authenticate. `timeout` is the read and write
    /// timeout of every step after the dial.
    pub(crate) async fn connect(source: &Source, settings: &Settings, timeout: Duration) -> Result<Self, Error> {
        let Some(bastion) = &settings.bastion else {
            let address = (source.host.as_str(), source.port);
            let tcp = match tokio::time::timeout(DIAL_TIMEOUT, tokio::net::TcpStream::connect(address)).await {
                Ok(Ok(stream)) => stream,
                _ => return Err(Error::Connection),
            };
            let _ = socket_keepalive(&tcp);
            return Self::login(Box::new(tcp), source, settings, timeout).await;
        };
        // `sshDatabaseConnector.Connect`: a forwarding that ended before the database sent a byte means the bastion
        // refused the host key, the login or the forwarding. Later failures keep their own errors.
        let forward = bastion.dial().map_err(Error::Ssh)?;
        let state = forward.state();
        Self::login(Box::new(forward), source, settings, timeout)
            .await
            .map_err(|error| if state.failed_before_database() { Error::Ssh(state.failure()) } else { error })
    }

    /// The handshake, TLS, the login and the session settings over a connected stream.
    async fn login(stream: Box<dyn Transport>, source: &Source, settings: &Settings, timeout: Duration) -> Result<Self, Error> {
        let mut conn = Self {
            stream,
            buffer: Vec::new(),
            start: 0,
            sequence: 0,
            capabilities: 0,
            ext_capabilities: 0,
            status: 0,
            affected_rows: 0,
            timeout,
            password: source.password.clone(),
            closed: false,
        };
        let (auth_data, server_capabilities, server_ext, plugin) = conn.read_handshake().await?;
        let plugin = if plugin.is_empty() { "mysql_native_password".to_owned() } else { plugin };
        // An unusable requested plugin falls back to the default one.
        let (response, plugin) = match conn.auth(&auth_data, &plugin) {
            Ok(response) => (response, plugin),
            Err(_) => (conn.auth(&auth_data, "mysql_native_password")?, "mysql_native_password".to_owned()),
        };
        conn.init_capabilities(server_capabilities, server_ext, !source.database.is_empty());
        conn.write_handshake_response(source, settings, &response, &plugin).await?;
        conn.handle_auth_result(&auth_data, &plugin).await?;
        // `handleParams`: the profile's session time zone, a canonical offset, on every physical connection.
        let zone = source.session_time_zone();
        if !zone.is_empty()
            && let Err(error) = conn.exec(&format!("SET time_zone = '{zone}'")).await
        {
            conn.close().await;
            return Err(error);
        }
        // `mysqlClientIdentityConnector`: after the login, refuse a session that did not present the identity.
        if settings.identity.as_ref().is_some_and(|identity| !identity.presented()) {
            conn.close().await;
            return Err(Error::Tls);
        }
        Ok(conn)
    }

    /// `readHandshakePacket`.
    async fn read_handshake(&mut self) -> Result<(Vec<u8>, u32, u32, String), Error> {
        let data = self.read_packet().await?;
        if data[0] == ERR {
            return Err(decode_error(&data));
        }
        if data[0] < 10 {
            return Err(Error::Failed);
        }
        let end = data[1..].iter().position(|byte| *byte == 0).ok_or(Error::Failed)?;
        let mut position = 1 + end + 1 + 4;
        if data.len() < position + 8 + 1 + 2 {
            return Err(Error::Failed);
        }
        let mut auth_data = data[position..position + 8].to_vec();
        position += 9;
        let mut capabilities = u32::from(u16::from_le_bytes([data[position], data[position + 1]]));
        if capabilities & CLIENT_PROTOCOL_41 == 0 {
            return Err(Error::Failed);
        }
        if capabilities & CLIENT_SSL == 0 {
            return Err(Error::Tls);
        }
        position += 2;
        if data.len() <= position {
            return Ok((auth_data, capabilities, 0, String::new()));
        }
        if data.len() < position + 3 + 2 + 7 + 4 + 12 {
            return Err(Error::Failed);
        }
        position += 3;
        capabilities |= u32::from(u16::from_le_bytes([data[position], data[position + 1]])) << 16;
        position += 2 + 7;
        let ext = if capabilities & CLIENT_MYSQL == 0 { u32::from_le_bytes(data[position..position + 4].try_into().unwrap_or_default()) } else { 0 };
        position += 4;
        auth_data.extend_from_slice(&data[position..position + 12]);
        position = (position + 13).min(data.len());
        let rest = &data[position..];
        let plugin = match rest.iter().position(|byte| *byte == 0) {
            Some(end) => &rest[..end],
            None => rest,
        };
        Ok((auth_data, capabilities, ext, String::from_utf8_lossy(plugin).into_owned()))
    }

    /// `initCapabilities`.
    fn init_capabilities(&mut self, server: u32, server_ext: u32, with_database: bool) {
        let mut client = CLIENT_MYSQL
            | CLIENT_LONG_FLAG
            | CLIENT_PROTOCOL_41
            | CLIENT_SECURE_CONN
            | CLIENT_TRANSACTIONS
            | CLIENT_PLUGIN_AUTH_LENENC_DATA
            | CLIENT_LOCAL_FILES
            | CLIENT_PLUGIN_AUTH
            | CLIENT_MULTI_RESULTS
            | CLIENT_CONNECT_ATTRS
            | CLIENT_DEPRECATE_EOF
            | CLIENT_FOUND_ROWS
            | CLIENT_SSL;
        if with_database {
            client |= CLIENT_CONNECT_WITH_DB;
        }
        self.capabilities = client & server;
        self.ext_capabilities = CLIENT_CACHE_METADATA & server_ext;
    }

    /// `writeHandshakeResponsePacket`: the SSL request, the TLS handshake, then the login.
    async fn write_handshake_response(&mut self, source: &Source, settings: &Settings, response: &[u8], plugin: &str) -> Result<(), Error> {
        let mut data = Vec::with_capacity(128);
        data.extend_from_slice(&self.capabilities.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.push(COLLATION);
        if self.capabilities & CLIENT_MYSQL == 0 {
            data.extend_from_slice(&[0; 19]);
            data.extend_from_slice(&self.ext_capabilities.to_le_bytes());
        } else {
            data.extend_from_slice(&[0; 23]);
        }
        self.write_packet(&data).await?;
        self.start_tls(settings).await?;
        data.extend_from_slice(source.user.as_bytes());
        data.push(0);
        append_lenenc_string(&mut data, response);
        if self.capabilities & CLIENT_CONNECT_WITH_DB != 0 {
            data.extend_from_slice(source.database.as_bytes());
            data.push(0);
        }
        data.extend_from_slice(plugin.as_bytes());
        data.push(0);
        if self.capabilities & CLIENT_CONNECT_ATTRS != 0 {
            let host = source.host.as_str();
            append_lenenc_string(&mut data, &connection_attributes(host));
        }
        self.write_packet(&data).await
    }

    /// Switch the stream to TLS. The server sends nothing between the SSL request and the handshake.
    async fn start_tls(&mut self, settings: &Settings) -> Result<(), Error> {
        if self.start != self.buffer.len() {
            return Err(Error::Failed);
        }
        let stream = std::mem::replace(&mut self.stream, Box::new(tokio::io::duplex(1).0));
        let connector = tokio_rustls::TlsConnector::from(settings.config.clone());
        let secure = connector.connect(settings.name.clone(), stream).await.map_err(|error| Error::io(&error))?;
        self.stream = Box::new(secure);
        Ok(())
    }

    /// `auth`: the first answer for `plugin`.
    fn auth(&self, data: &[u8], plugin: &str) -> Result<Vec<u8>, Error> {
        match plugin {
            "caching_sha2_password" => Ok(scramble_sha256(data, &self.password)),
            "mysql_native_password" => Ok(scramble_native(data.get(..20).ok_or(Error::Failed)?, &self.password)),
            "sha256_password" if self.password.is_empty() => Ok(vec![0]),
            // TLS is always on: the password goes as cleartext.
            "sha256_password" => Ok(cleartext(&self.password)),
            "client_ed25519" if data.len() == 32 => Ok(sign_ed25519(data, &self.password)),
            // ErrMalformPkt, ErrOldPassword, ErrCleartextPassword and ErrUnknownPlugin.
            _ => Err(Error::Failed),
        }
    }

    /// `handleAuthResult`.
    async fn handle_auth_result(&mut self, old_data: &[u8], plugin: &str) -> Result<(), Error> {
        let (mut data, switched) = self.read_auth_result().await?;
        let mut plugin = plugin.to_owned();
        let mut old_data = old_data.to_vec();
        if let Some(new_plugin) = switched {
            if let Some(new_data) = data.take() {
                old_data = new_data;
            }
            plugin = new_plugin;
            let response = self.auth(&old_data, &plugin)?;
            self.write_packet(&response).await?;
            let (next, again) = self.read_auth_result().await?;
            if again.is_some() {
                return Err(Error::Failed);
            }
            data = next;
        }
        let data = data.unwrap_or_default();
        match plugin.as_str() {
            "caching_sha2_password" => match data.as_slice() {
                [] => Ok(()),
                [CACHING_SHA2_FAST_AUTH_SUCCESS] => self.read_result_ok().await,
                [CACHING_SHA2_PERFORM_FULL_AUTH] => {
                    let password = cleartext(&self.password);
                    self.write_packet(&password).await?;
                    self.read_result_ok().await
                }
                _ => Err(Error::Failed),
            },
            // A public key request cannot follow a cleartext password over TLS.
            "sha256_password" if !data.is_empty() => Err(Error::Failed),
            _ => Ok(()),
        }
    }

    /// `readAuthResult`: more data, a plugin switch with its data, or the end of authentication.
    async fn read_auth_result(&mut self) -> Result<(Option<Vec<u8>>, Option<String>), Error> {
        let data = self.read_packet().await?;
        match data[0] {
            OK => {
                self.handle_ok(&data);
                Ok((None, None))
            }
            AUTH_MORE_DATA => Ok((Some(data[1..].to_vec()), None)),
            EOF => {
                if data.len() == 1 {
                    // mysql_old_password, which Go refuses (ErrOldPassword).
                    return Ok((None, Some("mysql_old_password".to_owned())));
                }
                let end = data.iter().position(|byte| *byte == 0).ok_or(Error::Failed)?;
                let plugin = String::from_utf8_lossy(&data[1..end]).into_owned();
                let mut auth_data = data[end + 1..].to_vec();
                if auth_data.last() == Some(&0) {
                    auth_data.pop();
                }
                Ok((Some(auth_data), Some(plugin)))
            }
            _ => Err(decode_error(&data)),
        }
    }

    /// `readResultOK`.
    async fn read_result_ok(&mut self) -> Result<(), Error> {
        let data = self.read_packet().await?;
        if data[0] == OK {
            self.handle_ok(&data);
            return Ok(());
        }
        Err(decode_error(&data))
    }

    /// `handleOkPacket`: the server status.
    fn handle_ok(&mut self, data: &[u8]) {
        let (rows, _, affected) = read_lenenc_int(&data[1..]);
        self.affected_rows = rows;
        let (_, _, insert) = read_lenenc_int(data.get(1 + affected..).unwrap_or_default());
        let position = 1 + affected + insert;
        if let Some(status) = data.get(position..position + 2) {
            self.status = u16::from_le_bytes([status[0], status[1]]);
        }
    }

    /// `readPacket`: one logical packet, joining parts of `MAX_PACKET` bytes.
    async fn read_packet(&mut self) -> Result<Vec<u8>, Error> {
        let mut previous: Option<Vec<u8>> = None;
        let mut invalid_sequence = false;
        loop {
            let header = self.read_exact(4).await?;
            let length = usize::from(header[0]) | usize::from(header[1]) << 8 | usize::from(header[2]) << 16;
            let sequence = header[3];
            if sequence != self.sequence {
                if previous.is_some() {
                    self.closed = true;
                    return Err(Error::Failed);
                }
                invalid_sequence = true;
            }
            self.sequence = sequence.wrapping_add(1);
            if length == 0 {
                return previous.ok_or_else(|| {
                    self.closed = true;
                    Error::Connection
                });
            }
            let body = self.read_exact(length).await?;
            if length < MAX_PACKET {
                let data = match previous {
                    Some(mut joined) => {
                        joined.extend_from_slice(&body);
                        joined
                    }
                    None => body,
                };
                // ErrPktSync, except for an error packet, which may carry any sequence number.
                if invalid_sequence {
                    self.closed = true;
                    if data[0] != ERR {
                        return Err(Error::Failed);
                    }
                }
                return Ok(data);
            }
            previous.get_or_insert_with(Vec::new).extend_from_slice(&body);
        }
    }

    /// Read `count` bytes, each read within the read timeout.
    async fn read_exact(&mut self, count: usize) -> Result<Vec<u8>, Error> {
        while self.buffer.len() - self.start < count {
            if self.start > 0 {
                self.buffer.drain(..self.start);
                self.start = 0;
            }
            let mut chunk = [0u8; 16 * 1024];
            let read = match tokio::time::timeout(self.timeout, self.stream.read(&mut chunk)).await {
                Ok(Ok(read)) if read > 0 => read,
                _ => {
                    self.closed = true;
                    return Err(Error::Connection);
                }
            };
            self.buffer.extend_from_slice(&chunk[..read]);
        }
        let data = self.buffer[self.start..self.start + count].to_vec();
        self.start += count;
        Ok(data)
    }

    /// `writePacket`: `payload` in packets of at most `MAX_PACKET` bytes.
    async fn write_packet(&mut self, payload: &[u8]) -> Result<(), Error> {
        if payload.len() > MAX_ALLOWED_PACKET {
            return Err(Error::Failed);
        }
        let mut rest = payload;
        loop {
            let size = rest.len().min(MAX_PACKET);
            let mut packet = Vec::with_capacity(4 + size);
            packet.extend_from_slice(&(size as u32).to_le_bytes()[..3]);
            packet.push(self.sequence);
            packet.extend_from_slice(&rest[..size]);
            let written = tokio::time::timeout(self.timeout, async {
                self.stream.write_all(&packet).await?;
                self.stream.flush().await
            })
            .await;
            if !matches!(written, Ok(Ok(()))) {
                self.closed = true;
                return Err(Error::Connection);
            }
            self.sequence = self.sequence.wrapping_add(1);
            if size != MAX_PACKET {
                return Ok(());
            }
            rest = &rest[size..];
        }
    }

    /// `writeCommandPacket` and `writeCommandPacketStr`.
    async fn command(&mut self, command: u8, argument: &[u8]) -> Result<(), Error> {
        if self.closed {
            return Err(Error::Connection);
        }
        self.sequence = 0;
        let mut data = Vec::with_capacity(1 + argument.len());
        data.push(command);
        data.extend_from_slice(argument);
        self.write_packet(&data).await
    }

    /// The rows the last statement changed, as `Result.RowsAffected` reports them.
    pub(crate) fn affected_rows(&self) -> u64 {
        self.affected_rows
    }

    /// `Ping`.
    pub(crate) async fn ping(&mut self) -> Result<(), Error> {
        self.command(COM_PING, &[]).await?;
        self.read_result_ok().await
    }

    /// `exec`: run `query` and discard any results.
    pub(crate) async fn exec(&mut self, query: &str) -> Result<(), Error> {
        self.command(COM_QUERY, query.as_bytes()).await?;
        let columns = self.read_result_header().await?;
        if columns > 0 {
            self.skip_columns(columns).await?;
            self.skip_rows().await?;
        }
        self.discard_results().await
    }

    /// `query` without arguments: the text protocol. The rows are read with [`Rows::next`].
    pub(crate) async fn query(&mut self, query: &str) -> Result<Rows<'_>, Error> {
        self.command(COM_QUERY, query.as_bytes()).await?;
        let count = self.read_result_header().await?;
        if count == 0 {
            let mut rows = Rows { conn: Some(self), columns: Vec::new(), done: true };
            rows.next_result_set().await?;
            return Ok(rows);
        }
        let columns = self.read_columns(count).await?;
        Ok(Rows { conn: Some(self), columns, done: false })
    }

    /// `readResultSetHeaderPacket` for a prepared statement: the column count and whether metadata follows.
    async fn read_statement_header(&mut self) -> Result<(usize, bool), Error> {
        let data = self.read_packet().await?;
        match data[0] {
            OK => {
                self.handle_ok(&data);
                Ok((0, false))
            }
            ERR => Err(decode_error(&data)),
            LOCAL_IN_FILE => {
                self.write_packet(&[]).await?;
                self.read_result_ok().await?;
                Err(Error::Failed)
            }
            _ => {
                let (count, _, size) = read_lenenc_int(&data);
                let follows = self.ext_capabilities & CLIENT_CACHE_METADATA == 0 || data.get(size) == Some(&1);
                Ok((usize::try_from(count).map_err(|_| Error::Failed)?, follows))
            }
        }
    }

    /// `Prepare`: COM_STMT_PREPARE.
    pub(crate) async fn prepare(&mut self, query: &str) -> Result<Statement, Error> {
        self.command(COM_STMT_PREPARE, query.as_bytes()).await?;
        let data = self.read_packet().await?;
        if data[0] != OK {
            return Err(decode_error(&data));
        }
        let fixed = data.get(1..9).ok_or(Error::Failed)?;
        let id = u32::from_le_bytes([fixed[0], fixed[1], fixed[2], fixed[3]]);
        let count = usize::from(u16::from_le_bytes([fixed[4], fixed[5]]));
        let params = usize::from(u16::from_le_bytes([fixed[6], fixed[7]]));
        if params > 0 {
            self.skip_columns(params).await?;
        }
        let mut columns = Vec::new();
        if count > 0 {
            if self.ext_capabilities & CLIENT_CACHE_METADATA != 0 {
                columns = self.read_columns(count).await?;
            } else {
                self.skip_columns(count).await?;
            }
        }
        Ok(Statement { id, params, columns })
    }

    /// `stmt.query`: COM_STMT_EXECUTE with the arguments (`writeExecutePacket`) and the binary result.
    pub(crate) async fn execute<'a>(&'a mut self, statement: &'a mut Statement, arguments: &[crate::parameters::Typed]) -> Result<BinaryRows<'a>, Error> {
        use crate::parameters::Typed;
        if statement.params != arguments.len() {
            // "argument count mismatch"
            return Err(Error::Failed);
        }
        self.sequence = 0;
        if self.closed {
            return Err(Error::Connection);
        }
        let mut data = vec![COM_STMT_EXECUTE];
        data.extend_from_slice(&statement.id.to_le_bytes());
        data.push(0);
        data.extend_from_slice(&1u32.to_le_bytes());
        if !arguments.is_empty() {
            let mut mask = vec![0u8; arguments.len().div_ceil(8)];
            let mut types = Vec::with_capacity(arguments.len() * 2);
            let mut values = Vec::new();
            for (index, argument) in arguments.iter().enumerate() {
                let mut flags = 0;
                let field = match argument {
                    Typed::Null => {
                        mask[index / 8] |= 1 << (index & 7);
                        field::NULL
                    }
                    Typed::Integer(number) => {
                        values.extend_from_slice(&number.to_le_bytes());
                        field::LONG_LONG
                    }
                    Typed::Unsigned(number) => {
                        values.extend_from_slice(&number.to_le_bytes());
                        flags = 0x80;
                        field::LONG_LONG
                    }
                    Typed::Real(number) => {
                        values.extend_from_slice(&number.to_bits().to_le_bytes());
                        field::DOUBLE
                    }
                    Typed::Boolean(value) => {
                        values.push(u8::from(*value));
                        field::TINY
                    }
                    Typed::Text(text) => {
                        append_lenenc_int(&mut values, text.len() as u64);
                        values.extend_from_slice(text.as_bytes());
                        field::STRING
                    }
                    Typed::Bytes(bytes) => {
                        append_lenenc_int(&mut values, bytes.len() as u64);
                        values.extend_from_slice(bytes);
                        field::STRING
                    }
                };
                types.extend_from_slice(&[field, flags]);
            }
            data.extend_from_slice(&mask);
            data.push(1);
            data.extend_from_slice(&types);
            data.extend_from_slice(&values);
        }
        self.write_packet(&data).await?;
        let (count, follows) = self.read_statement_header().await?;
        if count == 0 {
            return Ok(BinaryRows { conn: None, columns: Vec::new(), done: true });
        }
        let columns = if follows {
            let columns = self.read_columns(count).await?;
            statement.columns = columns.clone();
            columns
        } else {
            self.skip_eof().await?;
            statement.columns.clone()
        };
        Ok(BinaryRows { conn: Some(self), columns, done: false })
    }

    /// `stmt.Close`: COM_STMT_CLOSE, which has no answer.
    pub(crate) async fn close_statement(&mut self, statement: Statement) -> Result<(), Error> {
        if self.closed {
            return Ok(());
        }
        self.command(COM_STMT_CLOSE, &statement.id.to_le_bytes()).await
    }

    /// `readResultSetHeaderPacket`: the column count, zero after an OK packet.
    async fn read_result_header(&mut self) -> Result<usize, Error> {
        let data = self.read_packet().await?;
        match data[0] {
            OK => {
                self.handle_ok(&data);
                Ok(0)
            }
            ERR => Err(decode_error(&data)),
            // LOAD DATA LOCAL INFILE is never allowed here: go-sql-driver refuses files it was not given.
            LOCAL_IN_FILE => {
                self.write_packet(&[]).await?;
                self.read_result_ok().await?;
                Err(Error::Failed)
            }
            _ => {
                let (count, _, size) = read_lenenc_int(&data);
                if self.ext_capabilities & CLIENT_CACHE_METADATA != 0 && data.get(size) == Some(&0) {
                    // Metadata to reuse from a prepared statement; a text query never asks for it.
                    return Err(Error::Failed);
                }
                usize::try_from(count).map_err(|_| Error::Failed)
            }
        }
    }

    /// `readColumns`.
    async fn read_columns(&mut self, count: usize) -> Result<Vec<Column>, Error> {
        let mut columns = Vec::with_capacity(count);
        for _ in 0..count {
            let data = self.read_packet().await?;
            let mut position = 0;
            // Catalog, schema, table, original table.
            for _ in 0..4 {
                position += read_lenenc_string(&data[position..])?.1;
            }
            let (name, size) = read_lenenc_string(&data[position..])?;
            let name = String::from_utf8_lossy(name.unwrap_or_default()).into_owned();
            position += size;
            position += read_lenenc_string(&data[position..])?.1;
            position += 1;
            let fixed = data.get(position..position + 10).ok_or(Error::Failed)?;
            columns.push(Column {
                name,
                charset: u16::from_le_bytes([fixed[0], fixed[1]]),
                length: u32::from_le_bytes([fixed[2], fixed[3], fixed[4], fixed[5]]),
                field_type: fixed[6],
                flags: u16::from_le_bytes([fixed[7], fixed[8]]),
                decimals: fixed[9],
            });
        }
        self.skip_eof().await?;
        Ok(columns)
    }

    async fn skip_eof(&mut self) -> Result<(), Error> {
        if self.capabilities & CLIENT_DEPRECATE_EOF == 0 {
            self.read_packet().await?;
        }
        Ok(())
    }

    async fn skip_columns(&mut self, count: usize) -> Result<(), Error> {
        for _ in 0..count {
            self.read_packet().await?;
        }
        self.skip_eof().await
    }

    /// The status of an EOF or 0xFE OK packet at the end of rows.
    fn end_of_rows(&mut self, data: &[u8]) {
        if self.capabilities & CLIENT_DEPRECATE_EOF == 0 {
            if let Some(status) = data.get(3..5) {
                self.status = u16::from_le_bytes([status[0], status[1]]);
            }
        } else {
            self.handle_ok(data);
        }
    }

    /// `skipRows`.
    async fn skip_rows(&mut self) -> Result<(), Error> {
        loop {
            let data = self.read_packet().await?;
            match data[0] {
                ERR => return Err(decode_error(&data)),
                EOF if data.len() <= 0xff_ffff => {
                    self.end_of_rows(&data);
                    return Ok(());
                }
                _ => {}
            }
        }
    }

    /// `discardResults`.
    async fn discard_results(&mut self) -> Result<(), Error> {
        while self.status & STATUS_MORE_RESULTS != 0 {
            let columns = self.read_result_header().await?;
            if columns > 0 {
                self.skip_columns(columns).await?;
                self.skip_rows().await?;
            }
        }
        Ok(())
    }

    /// `Close`: COM_QUIT, then the socket goes.
    pub(crate) async fn close(mut self) {
        if !self.closed {
            let _ = self.command(COM_QUIT, &[]).await;
        }
        let _ = self.stream.shutdown().await;
    }
}

/// `decodeErrorPacket`.
fn decode_error(data: &[u8]) -> Error {
    if data.len() < 3 || data[0] != ERR {
        return Error::Failed;
    }
    let number = u16::from_le_bytes([data[1], data[2]]);
    let mut position = 3;
    let mut state = String::new();
    if data.get(3) == Some(&b'#') {
        if data.len() < 9 {
            return Error::Failed;
        }
        state = String::from_utf8_lossy(&data[4..9]).into_owned();
        position = 9;
    }
    Error::Server { number, state, message: String::from_utf8_lossy(&data[position..]).into_owned() }
}

/// Enable TCP keepalive, as go-sql-driver does on TCP connections.
fn socket_keepalive(stream: &tokio::net::TcpStream) -> std::io::Result<()> {
    socket2::SockRef::from(stream).set_keepalive(true)
}

/// A text result set (`textRows`), read row by row.
pub(crate) struct Rows<'a> {
    conn: Option<&'a mut Conn>,
    pub(crate) columns: Vec<Column>,
    done: bool,
}

impl Rows<'_> {
    /// `readRow`: the next row, or `None` after the last.
    pub(crate) async fn next(&mut self) -> Result<Option<Row>, Error> {
        if self.done {
            return Ok(None);
        }
        let Some(conn) = self.conn.as_deref_mut() else { return Ok(None) };
        let data = conn.read_packet().await?;
        if data[0] == EOF && data.len() <= 0xff_ffff {
            conn.end_of_rows(&data);
            self.done = true;
            if conn.status & STATUS_MORE_RESULTS == 0 {
                self.conn = None;
            }
            return Ok(None);
        }
        if data[0] == ERR {
            self.conn = None;
            return Err(decode_error(&data));
        }
        let mut row = Vec::with_capacity(self.columns.len());
        let mut position = 0;
        for _ in 0..self.columns.len() {
            let (value, size) = read_lenenc_string(&data[position..])?;
            position += size;
            row.push(value.map(<[u8]>::to_vec));
        }
        Ok(Some(row))
    }

    /// `nextNotEmptyResultSet` after a result with no columns.
    async fn next_result_set(&mut self) -> Result<(), Error> {
        loop {
            let Some(conn) = self.conn.as_deref_mut() else { return Ok(()) };
            if conn.status & STATUS_MORE_RESULTS == 0 {
                self.conn = None;
                return Ok(());
            }
            let count = conn.read_result_header().await?;
            if count > 0 {
                self.columns = conn.read_columns(count).await?;
                self.done = false;
                return Ok(());
            }
        }
    }

    /// `Close`: read what is left of this and any further results.
    pub(crate) async fn close(mut self) -> Result<(), Error> {
        let Some(conn) = self.conn.take() else { return Ok(()) };
        if conn.closed {
            return Err(Error::Connection);
        }
        if !self.done {
            conn.skip_rows().await?;
        }
        conn.discard_results().await
    }
}

/// A binary result set (`binaryRows`), read row by row.
pub(crate) struct BinaryRows<'a> {
    conn: Option<&'a mut Conn>,
    pub(crate) columns: Vec<Column>,
    done: bool,
}

impl BinaryRows<'_> {
    /// `binaryRows.readRow`: the next row, or `None` after the last.
    pub(crate) async fn next(&mut self) -> Result<Option<Vec<Value>>, Error> {
        if self.done {
            return Ok(None);
        }
        let Some(conn) = self.conn.as_deref_mut() else { return Ok(None) };
        let data = conn.read_packet().await?;
        if data[0] != OK {
            if data[0] == EOF {
                conn.end_of_rows(&data);
                self.done = true;
                if conn.status & STATUS_MORE_RESULTS == 0 {
                    self.conn = None;
                }
                return Ok(None);
            }
            self.conn = None;
            return Err(decode_error(&data));
        }
        decode_binary_row(&data, &self.columns).map(Some)
    }

    /// `Close`: read what is left of this and any further results.
    pub(crate) async fn close(mut self) -> Result<(), Error> {
        let Some(conn) = self.conn.take() else { return Ok(()) };
        if conn.closed {
            return Err(Error::Connection);
        }
        if !self.done {
            conn.skip_rows().await?;
        }
        conn.discard_results().await
    }
}

/// The values of one binary row packet.
fn decode_binary_row(data: &[u8], columns: &[Column]) -> Result<Vec<Value>, Error> {
    let mut position = 1 + ((columns.len() + 7 + 2) >> 3);
    let mask = data.get(1..position).ok_or(Error::Failed)?;
    let mut row = Vec::with_capacity(columns.len());
    let take = |position: usize, count: usize| data.get(position..position + count).ok_or(Error::Connection);
    for (index, column) in columns.iter().enumerate() {
        if (mask[(index + 2) >> 3] >> ((index + 2) & 7)) & 1 == 1 {
            row.push(Value::Null);
            continue;
        }
        let unsigned = column.flags & FLAG_UNSIGNED != 0;
        let value = match column.field_type {
            field::NULL => Value::Null,
            field::TINY => {
                let byte = take(position, 1)?[0];
                position += 1;
                Value::Int(if unsigned { i64::from(byte) } else { i64::from(byte as i8) })
            }
            field::SHORT | field::YEAR => {
                let bytes = take(position, 2)?;
                position += 2;
                let raw = u16::from_le_bytes([bytes[0], bytes[1]]);
                Value::Int(if unsigned { i64::from(raw) } else { i64::from(raw as i16) })
            }
            field::INT24 | field::LONG => {
                let bytes = take(position, 4)?;
                position += 4;
                let raw = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                Value::Int(if unsigned { i64::from(raw) } else { i64::from(raw as i32) })
            }
            field::LONG_LONG => {
                let bytes = take(position, 8)?;
                position += 8;
                let raw = u64::from_le_bytes(bytes.try_into().map_err(|_| Error::Failed)?);
                match i64::try_from(raw) {
                    Ok(value) if unsigned => Value::Int(value),
                    Err(_) if unsigned => Value::Bytes(raw.to_string().into_bytes()),
                    _ => Value::Int(raw as i64),
                }
            }
            field::FLOAT => {
                let bytes = take(position, 4)?;
                position += 4;
                Value::Float32(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            }
            field::DOUBLE => {
                let bytes = take(position, 8)?;
                position += 8;
                Value::Float64(f64::from_le_bytes(bytes.try_into().map_err(|_| Error::Failed)?))
            }
            field::DECIMAL
            | field::NEW_DECIMAL
            | field::VARCHAR
            | field::BIT
            | field::ENUM
            | field::SET
            | field::TINY_BLOB
            | field::MEDIUM_BLOB
            | field::LONG_BLOB
            | field::BLOB
            | field::VAR_STRING
            | field::STRING
            | field::GEOMETRY
            | field::JSON
            | field::VECTOR => {
                let (value, size) = read_lenenc_string(&data[position..])?;
                position += size;
                value.map_or(Value::Null, |value| Value::Bytes(value.to_vec()))
            }
            field::DATE | field::NEW_DATE | field::TIME | field::TIMESTAMP | field::DATETIME => {
                let (count, null, size) = read_lenenc_int(&data[position..]);
                position += size;
                if null {
                    row.push(Value::Null);
                    continue;
                }
                let count = usize::try_from(count).map_err(|_| Error::Failed)?;
                let source = take(position, count)?;
                let text = if column.field_type == field::TIME {
                    let length = match column.decimals {
                        0x00 | 0x1f => 8,
                        decimals @ 1..=6 => 9 + decimals,
                        _ => return Err(Error::Failed),
                    };
                    format_binary_time(source, length)?
                } else {
                    let length = if column.field_type == field::DATE {
                        10
                    } else {
                        match column.decimals {
                            0x00 | 0x1f => 19,
                            decimals @ 1..=6 => 20 + decimals,
                            _ => return Err(Error::Failed),
                        }
                    };
                    format_binary_date_time(source, length)?
                };
                position += count;
                Value::Bytes(text)
            }
            // "unknown field type"
            _ => return Err(Error::Failed),
        };
        row.push(value);
    }
    Ok(row)
}

const ZERO_DATE_TIME: &[u8] = b"0000-00-00 00:00:00.000000";

/// Two decimal digits of `value`, as go-sql-driver's `digits10`/`digits01` tables give them.
fn two_digits(output: &mut Vec<u8>, value: u8) -> Result<(), Error> {
    if value > 99 {
        return Err(Error::Failed);
    }
    output.push(b'0' + value / 10);
    output.push(b'0' + value % 10);
    Ok(())
}

/// `appendMicrosecs`.
fn append_microseconds(output: &mut Vec<u8>, source: &[u8], decimals: i32) -> Result<(), Error> {
    if decimals <= 0 {
        return Ok(());
    }
    if source.is_empty() {
        output.extend_from_slice(&b".000000"[..decimals as usize + 1]);
        return Ok(());
    }
    let bytes = source.get(..4).ok_or(Error::Failed)?;
    let micros = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let mut digits = Vec::with_capacity(6);
    for part in [micros / 10000, (micros % 10000) / 100, micros % 100] {
        two_digits(&mut digits, u8::try_from(part).map_err(|_| Error::Failed)?)?;
    }
    output.push(b'.');
    output.extend_from_slice(&digits[..(decimals as usize).min(6)]);
    Ok(())
}

/// `formatBinaryDateTime`.
fn format_binary_date_time(source: &[u8], length: u8) -> Result<Vec<u8>, Error> {
    if source.is_empty() {
        return Ok(ZERO_DATE_TIME[..usize::from(length)].to_vec());
    }
    if !matches!(length, 10 | 19 | 21..=26) || !matches!(source.len(), 4 | 7 | 11) {
        return Err(Error::Failed);
    }
    let mut output = Vec::with_capacity(usize::from(length));
    let year = u16::from_le_bytes([source[0], source[1]]);
    two_digits(&mut output, u8::try_from(year / 100).map_err(|_| Error::Failed)?)?;
    two_digits(&mut output, (year % 100) as u8)?;
    output.push(b'-');
    two_digits(&mut output, source[2])?;
    output.push(b'-');
    two_digits(&mut output, source[3])?;
    if length == 10 {
        return Ok(output);
    }
    if source.len() == 4 {
        output.extend_from_slice(&ZERO_DATE_TIME[10..usize::from(length)]);
        return Ok(output);
    }
    output.push(b' ');
    two_digits(&mut output, source[4])?;
    output.push(b':');
    two_digits(&mut output, source[5])?;
    output.push(b':');
    two_digits(&mut output, source[6])?;
    append_microseconds(&mut output, &source[7..], i32::from(length) - 20)?;
    Ok(output)
}

/// `formatBinaryTime`.
fn format_binary_time(source: &[u8], length: u8) -> Result<Vec<u8>, Error> {
    if source.is_empty() {
        return Ok(ZERO_DATE_TIME[11..11 + usize::from(length)].to_vec());
    }
    if !matches!(length, 8 | 10..=15) || !matches!(source.len(), 8 | 12) {
        return Err(Error::Failed);
    }
    let mut output = Vec::with_capacity(usize::from(length) + 2);
    if source[0] == 1 {
        output.push(b'-');
    }
    let days = u32::from_le_bytes([source[1], source[2], source[3], source[4]]);
    let hours = i64::from(days) * 24 + i64::from(source[5]);
    if hours >= 100 {
        output.extend_from_slice(hours.to_string().as_bytes());
    } else {
        two_digits(&mut output, hours as u8)?;
    }
    output.push(b':');
    two_digits(&mut output, source[6])?;
    output.push(b':');
    two_digits(&mut output, source[7])?;
    append_microseconds(&mut output, &source[8..], i32::from(length) - 9)?;
    Ok(output)
}

impl Column {
    /// go-sql-driver's `typeDatabaseName`, which `DatabaseTypeName` reports.
    pub(crate) fn database_type_name(&self) -> &'static str {
        let binary = self.charset == BINARY_COLLATION;
        let unsigned = self.flags & FLAG_UNSIGNED != 0;
        let pick = |when_binary: &'static str, otherwise: &'static str| if binary { when_binary } else { otherwise };
        let sign = |when_unsigned: &'static str, otherwise: &'static str| if unsigned { when_unsigned } else { otherwise };
        match self.field_type {
            field::BIT => "BIT",
            field::BLOB => pick("BLOB", "TEXT"),
            field::DATE | field::NEW_DATE => "DATE",
            field::DATETIME => "DATETIME",
            field::DECIMAL | field::NEW_DECIMAL => "DECIMAL",
            field::DOUBLE => "DOUBLE",
            field::ENUM => "ENUM",
            field::FLOAT => "FLOAT",
            field::GEOMETRY => "GEOMETRY",
            field::INT24 => sign("UNSIGNED MEDIUMINT", "MEDIUMINT"),
            field::JSON => "JSON",
            field::LONG => sign("UNSIGNED INT", "INT"),
            field::LONG_BLOB => pick("LONGBLOB", "LONGTEXT"),
            field::LONG_LONG => sign("UNSIGNED BIGINT", "BIGINT"),
            field::MEDIUM_BLOB => pick("MEDIUMBLOB", "MEDIUMTEXT"),
            field::NULL => "NULL",
            field::SET => "SET",
            field::SHORT => sign("UNSIGNED SMALLINT", "SMALLINT"),
            field::STRING if self.flags & FLAG_ENUM != 0 => "ENUM",
            field::STRING if self.flags & FLAG_SET != 0 => "SET",
            field::STRING => pick("BINARY", "CHAR"),
            field::TIME => "TIME",
            field::TIMESTAMP => "TIMESTAMP",
            field::TINY => sign("UNSIGNED TINYINT", "TINYINT"),
            field::TINY_BLOB => pick("TINYBLOB", "TINYTEXT"),
            field::VARCHAR | field::VAR_STRING => pick("VARBINARY", "VARCHAR"),
            field::YEAR => "YEAR",
            field::VECTOR => "VECTOR",
            _ => "",
        }
    }

    /// Whether go-sql-driver names the column type as binary (`typeDatabaseName`), which `formatValue` shows in hex:
    /// BIT, the BLOB types and BINARY and VARBINARY.
    fn binary(&self) -> bool {
        let binary = self.charset == BINARY_COLLATION;
        match self.field_type {
            field::BIT => true,
            field::BLOB | field::TINY_BLOB | field::MEDIUM_BLOB | field::LONG_BLOB | field::VARCHAR | field::VAR_STRING => binary,
            field::STRING => binary && self.flags & (FLAG_ENUM | FLAG_SET) == 0,
            _ => false,
        }
    }
}

/// The grid cell of a binary-protocol value (`formatGridValue`).
pub(crate) fn grid_cell(value: &Value, column: &Column) -> crate::values::Value {
    use crate::values::{Value as Cell, binary_preview, bounded_text, format_float, format_float32};
    match value {
        Value::Null => Cell { kind: "null", text: String::new() },
        Value::Int(number) => Cell { kind: "text", text: number.to_string() },
        Value::Float32(number) => Cell { kind: "text", text: format_float32(*number) },
        Value::Float64(number) => Cell { kind: "text", text: format_float(*number) },
        Value::Bytes(bytes) if column.binary() => binary_preview(bytes),
        Value::Bytes(bytes) => bounded_text(bytes),
    }
}

/// The release lines the driver supports: MySQL 8.4 or later 8.x, and the MariaDB long-term lines 10.11, 11.4 and
/// 11.8 (with any later 11.x, as before). MariaDB's short-term lines (11.0 to 11.3, 11.5 to 11.7) and anything before
/// 10.11 stay refused: they are out of maintenance and were never run against the driver. The restore also reads
/// `COLLATION_CHARACTER_SET_APPLICABILITY.FULL_COLLATION_NAME`, which MariaDB added in 10.10.
fn supported_release(flavor: &str, major: u64, minor: u64) -> bool {
    match flavor {
        "mysql" => major == 8 && minor >= 4,
        "mariadb" => major == 10 && minor == 11 || major == 11 && (minor == 4 || minor >= 8),
        _ => false,
    }
}

/// MariaDB 10.x puts `5.5.5-` before its version in the handshake so that old replication clients accept it, and a
/// proxy can pass that spelling on as `VERSION()`. The real version follows the prefix.
fn without_replication_prefix(text: &str) -> &str {
    match text.strip_prefix("5.5.5-") {
        Some(rest) if rest.to_lowercase().contains("mariadb") => rest,
        _ => text,
    }
}

/// `mysqlBackupVersion`: the first `major.minor.patch` of `text`, when it names a supported release line of `flavor`
/// (see [`supported_release`]), else "".
pub(crate) fn backup_version(text: &str, flavor: &str) -> String {
    let text = without_replication_prefix(text);
    let bytes = text.as_bytes();
    let digits = |from: usize| bytes[from..].iter().take_while(|byte| byte.is_ascii_digit()).count();
    if text.to_lowercase().contains("mariadb") != (flavor == "mariadb") {
        return String::new();
    }
    for start in 0..bytes.len() {
        if !bytes[start].is_ascii_digit() || start > 0 && bytes[start - 1].is_ascii_digit() {
            continue;
        }
        let major = digits(start);
        let dot = start + major;
        if bytes.get(dot) != Some(&b'.') {
            continue;
        }
        let minor = digits(dot + 1);
        let second = dot + 1 + minor;
        if minor == 0 || bytes.get(second) != Some(&b'.') {
            continue;
        }
        let patch = digits(second + 1);
        if patch == 0 {
            continue;
        }
        // `strconv.Atoi` of an out-of-range number gives 0.
        let value = |from: usize, count: usize| text[from..from + count].parse::<u64>().unwrap_or(0);
        let (major_number, minor_number) = (value(start, major), value(dot + 1, minor));
        return if supported_release(flavor, major_number, minor_number) { text[start..second + 1 + patch].to_owned() } else { String::new() };
    }
    String::new()
}

/// `mysqlServerFlavor`: `mysql` for MySQL 8.4 or later 8.x Community, Enterprise or Homebrew builds, `mariadb` for
/// a supported MariaDB line (10.11, 11.4, 11.8 or later 11.x; see [`supported_release`]), else nothing.
pub(crate) fn server_flavor(version: &str, comment: &str) -> Option<&'static str> {
    let version = without_replication_prefix(version);
    // `mysqlBackupVersion`: the first `major.minor.patch` in the text.
    let numbers = |text: &str| -> Option<(u64, u64)> {
        let bytes = text.as_bytes();
        let digits = |from: usize| bytes[from..].iter().take_while(|byte| byte.is_ascii_digit()).count();
        let mut start = 0;
        while start < bytes.len() {
            if bytes[start].is_ascii_digit() && (start == 0 || !bytes[start - 1].is_ascii_digit()) {
                let major = digits(start);
                let dot = start + major;
                if bytes.get(dot) == Some(&b'.') {
                    let minor = digits(dot + 1);
                    let second = dot + 1 + minor;
                    if minor > 0 && bytes.get(second) == Some(&b'.') && digits(second + 1) > 0 {
                        // `strconv.Atoi` of an out-of-range number gives 0.
                        let value = |from: usize, count: usize| text[from..from + count].parse().unwrap_or(0);
                        return Some((value(start, major), value(dot + 1, minor)));
                    }
                }
            }
            start += 1;
        }
        None
    };
    if version.to_lowercase().contains("mariadb") {
        return numbers(version).filter(|&(major, minor)| supported_release("mariadb", major, minor)).map(|_| "mariadb");
    }
    numbers(version).filter(|&(major, minor)| supported_release("mysql", major, minor))?;
    let comment = comment.to_lowercase();
    (comment.contains("mysql community server") || comment.contains("mysql enterprise server") || comment == "homebrew").then_some("mysql")
}

/// `setMySQLPreviewDeadline`: a server-side limit just inside the time left, unless the session's own is lower.
pub(crate) async fn set_preview_deadline(conn: &mut Conn, flavor: &str, deadline: tokio::time::Instant) -> Result<(), Error> {
    let variable = if flavor == "mariadb" { "max_statement_time" } else { "max_execution_time" };
    let mut rows = conn.query(&format!("SELECT @@session.{variable}")).await?;
    let row = rows.next().await?.ok_or(Error::Failed)?;
    rows.close().await?;
    let current: f64 = row
        .first()
        .and_then(|value| value.as_deref())
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| value.parse().ok())
        .ok_or(Error::Failed)?;
    let budget = deadline.saturating_duration_since(tokio::time::Instant::now());
    if budget.is_zero() {
        return Err(Error::Timeout);
    }
    let budget = budget - budget.min(Duration::from_millis(250)).min(budget / 10);
    let milliseconds = budget.as_millis().max(1);
    let (limit, requested) = if flavor == "mariadb" {
        (format!("{}.{:03}", milliseconds / 1000, milliseconds % 1000), milliseconds as f64 / 1000.0)
    } else {
        (milliseconds.to_string(), milliseconds as f64)
    };
    if current > 0.0 && current <= requested {
        return Ok(());
    }
    conn.exec(&format!("SET SESSION {variable} = {limit}")).await
}

/// What the statement is checked as (`readQueryPurpose`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Workspace,
    Explain,
    Bound,
    Cursor,
}

/// `query` and `explain` for MySQL and MariaDB (`runQueryRequest`): the statement, or the one at the cursor, with
/// its `{{name}}` parameters bound, in a read-only transaction, prepared and run with the binary protocol, and its
/// first rows as a grid.
pub async fn run_query(source: &Source, request: &crate::postgres::QueryText<'_>, plan: bool) -> Result<crate::postgres::Answer, Issue> {
    use crate::postgres::{Answer, MAX_SQL_BYTES, QUERY_GRID_BYTES, QUERY_ROW_LIMIT};
    const BUDGET: Duration = Duration::from_secs(12);
    let sql = request.sql;
    let settings = settings(source)?;
    if sql.trim().is_empty() || sql.len() > MAX_SQL_BYTES {
        return Err(Issue::Failed);
    }
    let deadline = tokio::time::Instant::now() + BUDGET;
    let mut conn: Option<Conn> = None;
    let work = async {
        conn = Some(Conn::connect(source, &settings, BUDGET).await?);
        let session = conn.as_mut().ok_or(Error::Failed)?;
        session.exec("START TRANSACTION READ ONLY").await?;
        let mut rows = session.query("SELECT @@session.sql_mode, VERSION(), @@version_comment").await?;
        let row = rows.next().await?.ok_or(Error::Failed)?;
        rows.close().await?;
        let [Some(mode), Some(version), Some(comment)] = row.as_slice() else { return Err(Error::Failed) };
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let dialect = crate::sql_check::Dialect::mysql(&text(mode));
        let mut purpose = if plan { Purpose::Explain } else { Purpose::Workspace };
        let mut statement = sql;
        let mut span = None;
        if let Some(cursor) = request.cursor {
            let resolved = crate::spans::at_cursor_in(sql, cursor, dialect).map_err(|_| Error::Failed)?;
            if resolved.start >= resolved.end || request.span.is_some_and(|expected| expected != resolved) {
                return Err(Error::Failed);
            }
            span = Some(resolved);
            statement = &sql[resolved.start..resolved.end];
            purpose = Purpose::Cursor;
        }
        let mut checked = statement.to_owned();
        let mut arguments = Vec::new();
        let mut required = Vec::new();
        if request.parameters.is_some() || statement.contains("{{") {
            let sites = if statement.contains("{{") { crate::parameters::sites_in(statement, dialect).map_err(|_| Error::Failed)? } else { Vec::new() };
            let bound = crate::parameters::bind(statement, &sites, request.parameters).map_err(|()| Error::Failed)?;
            required = bound.required;
            checked = crate::parameters::rewrite_marks(statement, &sites);
            if let Some(values) = request.parameters {
                arguments = sites
                    .iter()
                    .map(|site| values.get(&site.name).ok_or(()).and_then(crate::parameters::typed))
                    .collect::<Result<_, ()>>()
                    .map_err(|()| Error::Failed)?;
            }
            if purpose == Purpose::Workspace && (!arguments.is_empty() || !required.is_empty()) {
                purpose = Purpose::Bound;
            }
        }
        let allowed = match purpose {
            Purpose::Workspace => crate::sql_check::read_query_allowed_in(&checked, dialect),
            Purpose::Explain => crate::sql_check::explain_allowed_in(&checked, dialect),
            Purpose::Bound | Purpose::Cursor => crate::sql_check::bound_allowed_in(&checked, dialect),
        };
        if !allowed {
            return Err(Error::Failed);
        }
        if request.parameters.is_none() && !required.is_empty() {
            return Ok(Answer::Required { names: required, span });
        }
        let statement = if purpose == Purpose::Explain { format!("EXPLAIN {checked}") } else { checked };
        if let Some(flavor) = server_flavor(&text(version), &text(comment)) {
            set_preview_deadline(session, flavor, deadline).await?;
        }
        let started = std::time::Instant::now();
        let mut prepared = session.prepare(&statement).await?;
        let grid = {
            let rows = session.execute(&mut prepared, &arguments).await?;
            collect_grid(AnyRows::Binary(rows), QUERY_ROW_LIMIT, if plan { None } else { Some(QUERY_GRID_BYTES) }).await?
        };
        let elapsed = started.elapsed().as_millis();
        session.close_statement(prepared).await?;
        // The Go driver rolls back in a deferred call and ignores its result.
        let _ = session.exec("ROLLBACK").await;
        Ok(Answer::Preview { grid, elapsed_ms: elapsed, span })
    };
    let mut limits = crate::postgres::Limits::new(deadline.into_std(), settings.bastion.is_some());
    let result = limits.run(async { work.await.map_err(Issue::from) }).await;
    if let Some(conn) = conn {
        conn.close().await;
    }
    result
}

/// The values of a text-protocol row as go-sql-driver converts them (`textRows.readRow` without `parseTime`):
/// integers and floats parsed, everything else as the server sent it.
fn text_values(row: Row, columns: &[Column]) -> Result<Vec<Value>, Error> {
    row.into_iter()
        .zip(columns)
        .map(|(value, column)| {
            let Some(bytes) = value else { return Ok(Value::Null) };
            let text = || std::str::from_utf8(&bytes).map_err(|_| Error::Failed);
            Ok(match column.field_type {
                field::TINY | field::SHORT | field::INT24 | field::YEAR | field::LONG => Value::Int(text()?.parse().map_err(|_| Error::Failed)?),
                field::LONG_LONG if column.flags & FLAG_UNSIGNED != 0 => {
                    let number: u64 = text()?.parse().map_err(|_| Error::Failed)?;
                    i64::try_from(number).map_or_else(|_| Value::Bytes(number.to_string().into_bytes()), Value::Int)
                }
                field::LONG_LONG => Value::Int(text()?.parse().map_err(|_| Error::Failed)?),
                field::FLOAT => Value::Float32(text()?.parse().map_err(|_| Error::Failed)?),
                field::DOUBLE => Value::Float64(text()?.parse().map_err(|_| Error::Failed)?),
                _ => Value::Bytes(bytes),
            })
        })
        .collect()
}

/// Rows of either protocol: text for a statement without arguments, binary for a prepared one.
pub(crate) enum AnyRows<'a> {
    Text(Rows<'a>),
    Binary(BinaryRows<'a>),
}

impl AnyRows<'_> {
    pub(crate) fn columns(&self) -> &[Column] {
        match self {
            Self::Text(rows) => &rows.columns,
            Self::Binary(rows) => &rows.columns,
        }
    }

    pub(crate) async fn next(&mut self) -> Result<Option<Vec<Value>>, Error> {
        match self {
            Self::Text(rows) => match rows.next().await? {
                Some(row) => text_values(row, &rows.columns).map(Some),
                None => Ok(None),
            },
            Self::Binary(rows) => rows.next().await,
        }
    }

    pub(crate) async fn close(self) -> Result<(), Error> {
        match self {
            Self::Text(rows) => rows.close().await,
            Self::Binary(rows) => rows.close().await,
        }
    }
}

/// `collectGridWithBudget`: at most `limit` rows and, with a byte limit, at most that much encoded grid.
pub(crate) async fn collect_grid(mut rows: AnyRows<'_>, limit: usize, byte_limit: Option<usize>) -> Result<crate::postgres::Grid, Error> {
    use crate::postgres::{COLUMN_LIMIT, Grid};
    let columns = rows.columns().to_vec();
    if columns.is_empty() {
        // "This statement did not return any columns."
        return Err(Error::Failed);
    }
    let visible = columns.len().min(COLUMN_LIMIT);
    let mut grid = Grid {
        columns: columns[..visible].iter().map(|column| column.name.clone()).collect(),
        rows: Vec::new(),
        more_rows: false,
        hidden_columns: columns.len() - visible,
    };
    let mut remaining = match byte_limit {
        Some(limit) => Some(limit.checked_sub(crate::json::go_encoded_len(&grid)).ok_or(Error::Failed)?),
        None => None,
    };
    while let Some(row) = rows.next().await? {
        if grid.rows.len() == limit {
            grid.more_rows = true;
            break;
        }
        let cells: Vec<_> = row.iter().zip(&columns).take(visible).map(|(value, column)| grid_cell(value, column)).collect();
        if let Some(remaining) = remaining.as_mut() {
            let cost = crate::json::go_encoded_len(&cells) + usize::from(!grid.rows.is_empty());
            if cost > *remaining {
                grid.more_rows = true;
                break;
            }
            *remaining -= cost;
        }
        grid.rows.push(cells);
    }
    // Closing a clipped stream can surface a server error from unread rows.
    rows.close().await?;
    Ok(grid)
}

/// `readEngineGrid`: the statement as database/sql runs it (as text without arguments, else prepared) and its
/// first `limit` rows.
async fn read_grid(conn: &mut Conn, sql: &str, arguments: &[crate::parameters::Typed], limit: usize) -> Result<crate::postgres::Grid, Error> {
    if arguments.is_empty() {
        let rows = conn.query(sql).await?;
        return collect_grid(AnyRows::Text(rows), limit, None).await;
    }
    let mut statement = conn.prepare(sql).await?;
    let grid = {
        let rows = conn.execute(&mut statement, arguments).await?;
        collect_grid(AnyRows::Binary(rows), limit, None).await
    };
    let _ = conn.close_statement(statement).await;
    grid
}

/// An identifier quoted for MySQL (`quote`).
pub(crate) fn quote(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// The columns of a relation (`listColumns`): name, position in the primary key or 0, and whether it is invisible.
const COLUMNS: &str = "SELECT c.COLUMN_NAME,c.COLUMN_TYPE,c.IS_NULLABLE,c.COLUMN_DEFAULT,COALESCE(k.ORDINAL_POSITION,0),
			COALESCE(c.GENERATION_EXPRESSION<>'', FALSE), COALESCE(c.EXTRA, '') FROM INFORMATION_SCHEMA.COLUMNS c
			LEFT JOIN INFORMATION_SCHEMA.KEY_COLUMN_USAGE k ON k.TABLE_SCHEMA=c.TABLE_SCHEMA AND k.TABLE_NAME=c.TABLE_NAME
			  AND CAST(k.TABLE_SCHEMA AS BINARY)=CAST(c.TABLE_SCHEMA AS BINARY) AND CAST(k.TABLE_NAME AS BINARY)=CAST(c.TABLE_NAME AS BINARY)
			  AND CAST(k.COLUMN_NAME AS BINARY)=CAST(c.COLUMN_NAME AS BINARY) AND k.CONSTRAINT_NAME='PRIMARY'
			WHERE c.TABLE_SCHEMA=? AND c.TABLE_NAME=?
			  AND CAST(c.TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY) AND CAST(c.TABLE_NAME AS BINARY)=CAST(? AS BINARY)
			ORDER BY c.ORDINAL_POSITION";

/// A column of a relation as the browse query needs it.
pub(crate) struct RelationColumn {
    name: String,
    primary: i64,
    invisible: bool,
}

/// database/sql's conversion of a value scanned into an integer.
fn scanned_int(value: &Value) -> Result<i64, Error> {
    match value {
        Value::Int(number) => Ok(*number),
        Value::Bytes(bytes) => std::str::from_utf8(bytes).ok().and_then(|text| text.parse().ok()).ok_or(Error::Failed),
        _ => Err(Error::Failed),
    }
}

/// database/sql's conversion of a value scanned into a bool (`driver.Bool`, or `strconv.ParseBool` of text).
fn scanned_bool(value: &Value) -> Result<bool, Error> {
    match value {
        Value::Int(1) => Ok(true),
        Value::Int(0) => Ok(false),
        Value::Bytes(bytes) => match bytes.as_slice() {
            b"1" | b"t" | b"T" | b"TRUE" | b"true" | b"True" => Ok(true),
            b"0" | b"f" | b"F" | b"FALSE" | b"false" | b"False" => Ok(false),
            _ => Err(Error::Failed),
        },
        _ => Err(Error::Failed),
    }
}

/// `listColumns` for MySQL.
pub(crate) async fn relation_columns(conn: &mut Conn, object: &crate::browse::Object) -> Result<Vec<RelationColumn>, Error> {
    use crate::parameters::Typed;
    let mut statement = conn.prepare(COLUMNS).await?;
    let arguments = [&object.schema, &object.name, &object.schema, &object.name].map(|text| Typed::Text(text.clone()));
    let columns = {
        let mut rows = conn.execute(&mut statement, &arguments).await?;
        let mut columns = Vec::new();
        while let Some(row) = rows.next().await? {
            let text = |index: usize| match row.get(index) {
                Some(Value::Bytes(bytes)) => Ok(String::from_utf8_lossy(bytes).into_owned()),
                _ => Err(Error::Failed),
            };
            let (name, _, _) = (text(0)?, text(1)?, text(2)?);
            let primary = scanned_int(row.get(4).ok_or(Error::Failed)?)?;
            scanned_bool(row.get(5).ok_or(Error::Failed)?)?;
            let extra = text(6)?;
            columns.push(RelationColumn { name, primary, invisible: extra.split_whitespace().any(|attribute| attribute == "INVISIBLE") });
        }
        rows.close().await?;
        columns
    };
    let _ = conn.close_statement(statement).await;
    Ok(columns)
}

/// The `SELECT` for a page of the object and its parameters (`dataQuery` for MySQL).
pub(crate) fn data_query(
    object: &crate::browse::Object,
    columns: &[RelationColumn],
    settings: &crate::browse::Settings<'_>,
) -> Result<(String, Vec<String>), Error> {
    let known = |name: &str| columns.iter().any(|column| column.name == name);
    let mut ordering = Vec::new();
    for (column, descending) in &settings.sorts {
        if !known(column) {
            return Err(Error::Failed);
        }
        ordering.push(format!("{}{}", quote(column), if *descending { " DESC" } else { " ASC" }));
    }
    let mut keys: Vec<&RelationColumn> =
        columns.iter().filter(|column| column.primary > 0 && !settings.sorts.iter().any(|(sorted, _)| *sorted == column.name)).collect();
    keys.sort_by_key(|column| column.primary);
    ordering.extend(keys.into_iter().map(|column| quote(&column.name)));
    let mut params = Vec::new();
    let mut contains = |column: &str, term: &str| {
        params.push(term.to_owned());
        format!("locate(lower(?),lower(CAST({} AS CHAR)))>0", quote(column))
    };
    let mut clauses = Vec::new();
    for (column, term) in &settings.filters {
        if !known(column) {
            return Err(Error::Failed);
        }
        clauses.push(contains(column, term));
    }
    let mut filter = if clauses.is_empty() { String::new() } else { format!(" WHERE {}", clauses.join(" AND ")) };
    if !settings.search.is_empty() {
        let matches: Vec<String> = columns.iter().filter(|column| !column.invisible).map(|column| contains(&column.name, settings.search)).collect();
        if matches.is_empty() {
            // "The relation has no searchable columns."
            return Err(Error::Failed);
        }
        filter.push_str(if filter.is_empty() { " WHERE " } else { " AND " });
        filter.push_str(&format!("({})", matches.join(" OR ")));
    }
    let ordering = if ordering.is_empty() { String::new() } else { format!(" ORDER BY {}", ordering.join(", ")) };
    let table = if object.schema.is_empty() { quote(&object.name) } else { format!("{}.{}", quote(&object.schema), quote(&object.name)) };
    Ok((format!("SELECT * FROM {table}{filter}{ordering}"), params))
}

/// `requireVisibleCatalogObject`: the object must still be in the object list, with the same kind.
pub(crate) async fn require_visible(conn: &mut Conn, object: &crate::browse::Object) -> Result<(), Error> {
    if object.name.is_empty() || object.name.contains('\0') || object.schema.contains('\0') {
        return Err(Error::Failed);
    }
    let sql = format!(
        "SELECT object_schema, object_name, object_kind FROM ({OBJECT_LIST_SOURCE}) AS candidate WHERE CAST(object_schema AS BINARY) = CAST(? AS BINARY) AND CAST(object_name AS BINARY) = CAST(? AS BINARY) LIMIT 2"
    );
    let (rows, more) = catalog_rows(conn, &sql, &[&object.schema, &object.name], 1).await?;
    if more || crate::browse::objects(rows).map_err(|_| Error::Failed)? != [object.clone()] {
        return Err(Error::Failed);
    }
    Ok(())
}

/// `open-object` for MySQL and MariaDB (`browse`): a page of a table or view in a read-only transaction.
pub async fn open_object(source: &Source, object: &crate::browse::Object, browse: Option<&crate::browse::Browse>) -> Result<crate::postgres::Grid, Issue> {
    use crate::browse::PAGE_SIZE;
    let settings = crate::browse::settings(browse)?.without_cursor()?;
    with_conn(source, OPERATION_BUDGET, async |conn: &mut Conn| {
        conn.exec("START TRANSACTION READ ONLY").await?;
        require_visible(conn, object).await?;
        let columns = relation_columns(conn, object).await?;
        let (sql, params) = data_query(object, &columns, &settings)?;
        let sql = format!("{sql} LIMIT {} OFFSET {}", PAGE_SIZE + 1, settings.page * PAGE_SIZE as u64);
        let arguments: Vec<crate::parameters::Typed> = params.into_iter().map(crate::parameters::Typed::Text).collect();
        let grid = read_grid(conn, &sql, &arguments, PAGE_SIZE).await?;
        // The Go driver rolls back in a deferred call and ignores its result.
        let _ = conn.exec("ROLLBACK").await;
        Ok(grid)
    })
    .await
}

/// `sql-catalog` for MySQL and MariaDB: the columns of the current database's relations, the selected relation's
/// first, then one ordinal position across all relations at a time.
pub async fn sql_catalog(source: &Source, priority: &crate::browse::Object) -> Result<crate::sql_catalog::Catalog, Issue> {
    use crate::sql_catalog::{BUDGET, COLUMN_LIMIT};
    let (schema, name) = crate::sql_catalog::priority(priority);
    let sql = format!(
        "SELECT c.TABLE_SCHEMA,c.TABLE_NAME,c.COLUMN_NAME,FALSE FROM INFORMATION_SCHEMA.COLUMNS AS c
			WHERE TABLE_SCHEMA=DATABASE() AND CASE @@lower_case_table_names
	WHEN 0 THEN CAST(TABLE_SCHEMA AS BINARY)=CAST(DATABASE() AS BINARY)
	ELSE CAST(LOWER(CONVERT(TABLE_SCHEMA USING utf8mb4)) AS BINARY)=CAST(LOWER(CONVERT(DATABASE() USING utf8mb4)) AS BINARY) END
			ORDER BY (CAST(c.TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY) AND CAST(c.TABLE_NAME AS BINARY)=CAST(? AS BINARY)) DESC,
			c.ORDINAL_POSITION,CAST(c.TABLE_SCHEMA AS BINARY),CAST(c.TABLE_NAME AS BINARY) LIMIT {}",
        COLUMN_LIMIT + 1
    );
    let rows = with_conn(source, BUDGET, async |conn: &mut Conn| {
        conn.exec("START TRANSACTION READ ONLY").await?;
        let (rows, _) = catalog_rows(conn, &sql, &[schema, name], COLUMN_LIMIT + 1).await?;
        // The Go driver rolls back in a deferred call and ignores its result.
        let _ = conn.exec("ROLLBACK").await;
        Ok(rows)
    })
    .await?;
    let rows = rows
        .into_iter()
        .map(|row| match <[Option<String>; 4]>::try_from(row) {
            Ok([Some(schema), Some(name), Some(column), Some(visible)]) if visible == "0" || visible == "1" => Ok((schema, name, column, visible == "1")),
            _ => Err(Issue::Failed),
        })
        .collect::<Result<Vec<crate::sql_catalog::Row>, Issue>>()?;
    Ok(crate::sql_catalog::collect(rows))
}

/// `session-activity` for MySQL and MariaDB (`readSessionActivity`): the same login's other sessions in the current
/// database, from `performance_schema` when it is on and readable, else from `information_schema`.
pub async fn session_activity(source: &Source) -> Result<crate::postgres::Grid, Issue> {
    const LIMIT: usize = 100;
    let statement = |schema: &str| {
        format!(
            "SELECT p.ID AS `Session ID`, p.COMMAND AS `State`, GREATEST(0, p.TIME) AS `State age (s)`, NULLIF(p.STATE, '') AS `Wait / stage` \
             FROM {schema}.PROCESSLIST AS p WHERE p.ID <> CONNECTION_ID() AND CAST(p.USER AS BINARY) = CAST(? AS BINARY) \
             AND CAST(p.DB AS BINARY) = CAST(DATABASE() AS BINARY) ORDER BY (p.COMMAND = 'Sleep') ASC, p.TIME DESC, p.ID LIMIT {}",
            LIMIT + 1
        )
    };
    let user = [crate::parameters::Typed::Text(source.user.clone())];
    with_conn(source, OPERATION_BUDGET, async |conn: &mut Conn| {
        conn.exec("START TRANSACTION READ ONLY").await?;
        let mut rows = conn.query("SELECT @@performance_schema").await?;
        let row = rows.next().await?.ok_or(Error::Failed)?;
        let columns = rows.columns.clone();
        rows.close().await?;
        let enabled = scanned_bool(text_values(row, &columns)?.first().ok_or(Error::Failed)?)?;
        if enabled {
            let grid = read_grid(conn, &statement("performance_schema"), &user, LIMIT).await;
            // A schema or table that is denied or missing falls back to information_schema.
            if !matches!(grid, Err(Error::Server { number: 1044 | 1109 | 1142 | 1146, .. })) {
                let _ = conn.exec("ROLLBACK").await;
                return grid;
            }
        }
        let grid = read_grid(conn, &statement("information_schema"), &user, LIMIT).await;
        // The Go driver rolls back in a deferred call and ignores its result.
        let _ = conn.exec("ROLLBACK").await;
        grid
    })
    .await
}

/// One operation's connection: connect within the budget, run `work` until the budget ends, and close.
async fn with_conn<T>(source: &Source, budget: Duration, work: impl AsyncFnOnce(&mut Conn) -> Result<T, Error>) -> Result<T, Issue> {
    with_conn_limits(source, budget, std::time::Instant::now() + budget, false, work).await
}

/// [`with_conn`] ending at `deadline` and, with `sigterm`, cancelled by SIGTERM as the Go driver's context is. An
/// interrupted connection is cut, as go-sql-driver closes its socket.
pub(crate) async fn with_conn_limits<T>(
    source: &Source,
    budget: Duration,
    deadline: std::time::Instant,
    sigterm: bool,
    work: impl AsyncFnOnce(&mut Conn) -> Result<T, Error>,
) -> Result<T, Issue> {
    run_conn(source, budget, deadline, sigterm, async |conn: &mut Conn| work(conn).await.map_err(Issue::from)).await
}

/// An operation's error that a failed MySQL call converts into, and that says how a failed connection is reported.
pub(crate) trait ConnFailure: crate::postgres::Failure + From<Error> {
    fn connect_failed_mysql(error: Error) -> Self {
        Self::from(error)
    }
}

impl ConnFailure for Issue {}
impl ConnFailure for crate::schema::SchemaError {}

/// [`with_conn_limits`] for work with its own error type, such as the error texts of the schema operations.
pub(crate) async fn run_conn<T, E: ConnFailure>(
    source: &Source,
    budget: Duration,
    deadline: std::time::Instant,
    sigterm: bool,
    work: impl AsyncFnOnce(&mut Conn) -> Result<T, E>,
) -> Result<T, E> {
    let settings = settings(source).map_err(E::connect_failed)?;
    // Over a bastion the Go driver always listens for SIGTERM, so the OpenSSH process does not outlive it.
    let mut limits = crate::postgres::Limits::new(deadline, sigterm || settings.bastion.is_some());
    let mut conn: Option<Conn> = None;
    let result = limits
        .run(async {
            conn = Some(Conn::connect(source, &settings, budget).await.map_err(E::connect_failed_mysql)?);
            work(conn.as_mut().ok_or(Error::Failed)?).await
        })
        .await;
    if let Some(conn) = conn
        && !matches!(&result, Err(error) if error.interrupted())
    {
        conn.close().await;
    }
    result
}

/// The rows of a catalog statement as text, at most `limit` of them, with whether there were more (`readObjects`).
/// Without arguments the statement goes as text, as database/sql sends it; with them it is prepared.
pub(crate) async fn catalog_rows(conn: &mut Conn, sql: &str, arguments: &[&str], limit: usize) -> Result<(Vec<Vec<Option<String>>>, bool), Error> {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let mut found = Vec::new();
    if arguments.is_empty() {
        let mut rows = conn.query(sql).await?;
        while let Some(row) = rows.next().await? {
            if found.len() == limit {
                // The Go driver returns here; closing the rows reads the rest and any error there is ignored.
                let _ = rows.close().await;
                return Ok((found, true));
            }
            found.push(row.iter().map(|value| value.as_deref().map(text)).collect());
        }
        rows.close().await?;
        return Ok((found, false));
    }
    let mut statement = conn.prepare(sql).await?;
    let arguments: Vec<crate::parameters::Typed> = arguments.iter().map(|argument| crate::parameters::Typed::Text((*argument).to_owned())).collect();
    let more = {
        let mut rows = conn.execute(&mut statement, &arguments).await?;
        let mut more = false;
        while let Some(row) = rows.next().await? {
            if found.len() == limit {
                more = true;
                break;
            }
            let cells = row
                .iter()
                .map(|value| match value {
                    Value::Null => None,
                    Value::Bytes(bytes) => Some(text(bytes)),
                    Value::Int(number) => Some(number.to_string()),
                    Value::Float32(number) => Some(number.to_string()),
                    Value::Float64(number) => Some(number.to_string()),
                })
                .collect();
            found.push(cells);
        }
        if more {
            let _ = rows.close().await;
        } else {
            rows.close().await?;
        }
        more
    };
    // database/sql closes the statement with the rows and ignores the result.
    let _ = conn.close_statement(statement).await;
    Ok((found, more))
}

/// The tables and views of the current database (`objectListSource`).
pub(crate) const OBJECT_LIST_SOURCE: &str =
    "SELECT TABLE_SCHEMA AS object_schema, TABLE_NAME AS object_name, IF(TABLE_TYPE='VIEW','view','table') AS object_kind
			FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_SCHEMA=DATABASE() AND CASE @@lower_case_table_names
	WHEN 0 THEN CAST(TABLE_SCHEMA AS BINARY)=CAST(DATABASE() AS BINARY)
	ELSE CAST(LOWER(CONVERT(TABLE_SCHEMA USING utf8mb4)) AS BINARY)=CAST(LOWER(CONVERT(DATABASE() USING utf8mb4)) AS BINARY) END";

/// The budget of a catalog read (`operationTimeout`).
const OPERATION_BUDGET: Duration = Duration::from_secs(12);

/// `objects` for MySQL and MariaDB: the tables and views of the current database, by name.
pub async fn list_objects(source: &Source) -> Result<(Vec<crate::browse::Object>, bool), Issue> {
    use crate::browse::OBJECT_LIMIT;
    let (rows, more) = with_conn(source, OPERATION_BUDGET, async |conn: &mut Conn| {
        catalog_rows(conn, &format!("{OBJECT_LIST_SOURCE} ORDER BY object_schema, object_name LIMIT {}", OBJECT_LIMIT + 1), &[], OBJECT_LIMIT).await
    })
    .await?;
    Ok((crate::browse::objects(rows)?, more))
}

/// `lookup-object` for MySQL and MariaDB: the table or view with exactly this schema and name, if there is one.
pub async fn lookup_object(source: &Source, object: &crate::browse::Object) -> Result<Vec<crate::browse::Object>, Issue> {
    settings(source)?;
    if !crate::browse::valid_catalog_identifier(&object.schema) || !crate::browse::valid_catalog_identifier(&object.name) || !object.kind.is_empty() {
        return Err(Issue::Failed);
    }
    let sql = format!(
        "SELECT object_schema,object_name,object_kind FROM ({OBJECT_LIST_SOURCE}) AS candidate WHERE CAST(object_schema AS BINARY)=CAST(? AS BINARY) AND CAST(object_name AS BINARY)=CAST(? AS BINARY) LIMIT 2"
    );
    let (rows, _) = with_conn(source, OPERATION_BUDGET, async |conn: &mut Conn| catalog_rows(conn, &sql, &[&object.schema, &object.name], 1).await).await?;
    crate::browse::objects(rows)
}

/// `search-objects` for MySQL and MariaDB: a page of objects whose qualified name or kind contains the text.
pub async fn search_objects(source: &Source, search: &crate::browse::ObjectSearch) -> Result<(Vec<crate::browse::Object>, bool), Issue> {
    settings(source)?;
    let (sql, params) = crate::browse::search_sql(search, true)?;
    let params: Vec<&str> = params.iter().map(String::as_str).collect();
    let (rows, more) = with_conn(source, OPERATION_BUDGET, async |conn: &mut Conn| catalog_rows(conn, &sql, &params, crate::browse::SEARCH_PAGE).await).await?;
    Ok((crate::browse::objects(rows)?, more))
}

/// `verify-profile` for MySQL and MariaDB (`connectionDiagnostics`): connect, ping, and read the server, database
/// and user in a read-only transaction.
pub async fn verify_profile(source: &Source) -> Result<(), Issue> {
    const BUDGET: Duration = Duration::from_secs(12);
    let settings = settings(source)?;
    let deadline = tokio::time::Instant::now() + BUDGET;
    let mut conn: Option<Conn> = None;
    let work = async {
        conn = Some(Conn::connect(source, &settings, BUDGET).await?);
        let session = conn.as_mut().ok_or(Error::Failed)?;
        session.ping().await?;
        session.exec("START TRANSACTION READ ONLY").await?;
        let mut rows = session.query("SELECT VERSION(), DATABASE(), CURRENT_USER()").await?;
        let row = rows.next().await?.ok_or(Error::Failed)?;
        rows.close().await?;
        if row.iter().any(Option::is_none) {
            // Scanning NULL into a string fails.
            return Err(Error::Failed);
        }
        // `mysqlReadOnlyDiagnostic`: an uninstrumented server or a restricted role still passes.
        let access = async {
            let mut rows = session
                .query(
                    "SELECT event.ACCESS_MODE FROM performance_schema.events_transactions_current AS event
		JOIN performance_schema.threads AS thread ON thread.THREAD_ID=event.THREAD_ID
		WHERE thread.PROCESSLIST_ID=CONNECTION_ID() AND event.STATE='ACTIVE'",
                )
                .await?;
            let row = rows.next().await?;
            rows.close().await?;
            Ok::<_, Error>(row)
        }
        .await;
        if let Ok(Some(row)) = access
            && row.first().is_some_and(|value| value.as_deref() != Some(b"READ ONLY".as_slice()))
        {
            return Err(Error::Failed);
        }
        session.exec("ROLLBACK").await
    };
    let mut limits = crate::postgres::Limits::new(deadline.into_std(), settings.bastion.is_some());
    let result = limits.run(async { work.await.map_err(Issue::from) }).await;
    if let Some(conn) = conn {
        conn.close().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_encoded_integers_follow_go() {
        for value in [0u64, 250, 251, 0xffff, 0x1_0000, 0xff_ffff, 0x100_0000, u64::MAX] {
            let mut data = Vec::new();
            append_lenenc_int(&mut data, value);
            assert_eq!(read_lenenc_int(&data), (value, false, data.len()), "{value}");
        }
        assert_eq!(read_lenenc_int(&[0xfb]), (0, true, 1));
    }

    #[test]
    fn scrambles_match_go() {
        // go-sql-driver's TestScrambleSHA256Pass and TestScramblePassword.
        let scramble = [10, 47, 74, 111, 75, 73, 34, 48, 88, 76, 114, 74, 37, 13, 3, 80, 82, 2, 23, 21];
        let hex = |bytes: Vec<u8>| bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        assert_eq!(hex(scramble_native(&scramble, "secret")), "6a149bdd80bda1ebf0fa2bd2cf2e9717fecc34bb");
        assert_eq!(hex(scramble_sha256(&scramble, "secret")), "f490e76f66d9d86665ce54d98c78d0acfe2fb0b08b423da807144873d30b312c");
        assert_eq!(hex(scramble_sha256(&scramble, "secret2")), "abc3934a012cf342e876071c8ee202de51785b430258a7a0138bc79c4d800bc6");
        assert!(scramble_native(&scramble, "").is_empty() && scramble_sha256(&scramble, "").is_empty());
    }

    #[test]
    fn ed25519_signatures_match_go() {
        // go-sql-driver's TestEd25519Auth, from MariaDB's own ed25519-t.c.
        let expected = [
            232, 61, 201, 63, 67, 63, 51, 53, 86, 73, 238, 35, 170, 117, 146, 214, 26, 17, 35, 9, 8, 132, 245, 141, 48, 99, 66, 58, 36, 228, 48, 84, 115, 254,
            187, 168, 88, 162, 249, 57, 35, 85, 79, 238, 167, 106, 68, 117, 56, 135, 171, 47, 20, 14, 133, 79, 15, 229, 124, 160, 176, 100, 138, 14,
        ];
        assert_eq!(sign_ed25519(b"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "foobar"), expected);
    }

    #[test]
    fn binary_dates_and_times_follow_go() {
        // go-sql-driver's TestFormatBinaryDateTime and TestFormatBinaryTime cases.
        let date_time = |source: &[u8], length| String::from_utf8(format_binary_date_time(source, length).unwrap()).unwrap();
        assert_eq!(date_time(&[], 19), "0000-00-00 00:00:00");
        assert_eq!(date_time(&[], 10), "0000-00-00");
        assert_eq!(date_time(&[222, 7, 3, 15], 10), "2014-03-15");
        assert_eq!(date_time(&[222, 7, 3, 15], 19), "2014-03-15 00:00:00");
        assert_eq!(date_time(&[222, 7, 3, 15, 11, 22, 33], 19), "2014-03-15 11:22:33");
        assert_eq!(date_time(&[222, 7, 3, 15, 11, 22, 33, 64, 226, 1, 0], 26), "2014-03-15 11:22:33.123456");
        assert_eq!(date_time(&[222, 7, 3, 15, 11, 22, 33, 64, 226, 1, 0], 23), "2014-03-15 11:22:33.123");
        assert_eq!(date_time(&[222, 7, 3, 15, 11, 22, 33], 22), "2014-03-15 11:22:33.00");
        let time = |source: &[u8], length| String::from_utf8(format_binary_time(source, length).unwrap()).unwrap();
        assert_eq!(time(&[], 8), "00:00:00");
        assert_eq!(time(&[], 15), "00:00:00.000000");
        assert_eq!(time(&[0, 0, 0, 0, 0, 1, 2, 3], 8), "01:02:03");
        assert_eq!(time(&[1, 2, 0, 0, 0, 1, 2, 3], 8), "-49:02:03");
        assert_eq!(time(&[0, 5, 0, 0, 0, 1, 2, 3, 64, 226, 1, 0], 15), "121:02:03.123456");
        assert_eq!(time(&[0, 0, 0, 0, 0, 1, 2, 3, 64, 226, 1, 0], 12), "01:02:03.123");
    }

    #[test]
    fn server_flavors_follow_go() {
        assert_eq!(server_flavor("8.4.13", "Homebrew"), Some("mysql"));
        assert_eq!(server_flavor("8.4.3", "MySQL Community Server - GPL"), Some("mysql"));
        assert_eq!(server_flavor("9.1.0", "MySQL Community Server - GPL"), None);
        assert_eq!(server_flavor("8.0.40", "MySQL Community Server - GPL"), None);
        assert_eq!(server_flavor("8.4.2-2", "Percona Server (GPL)"), None);
        assert_eq!(server_flavor("11.8.10-MariaDB", "Homebrew"), Some("mariadb"));
        // The long-term MariaDB lines, with or without the replication prefix MariaDB 10.x sends.
        assert_eq!(server_flavor("5.5.5-11.8.2-MariaDB-log", ""), Some("mariadb"));
        assert_eq!(server_flavor("11.4.5-MariaDB", ""), Some("mariadb"));
        assert_eq!(server_flavor("11.4.14-MariaDB", "Homebrew"), Some("mariadb"));
        assert_eq!(server_flavor("10.11.20-MariaDB", "Homebrew"), Some("mariadb"));
        assert_eq!(server_flavor("5.5.5-10.11.6-MariaDB-1:10.11.6+maria~ubu2204", "mariadb.org binary distribution"), Some("mariadb"));
        assert_eq!(server_flavor("12.0.2-MariaDB", ""), None);
        // Short-term and unmaintained lines stay refused.
        for version in ["10.6.21-MariaDB", "10.10.7-MariaDB", "11.0.6-MariaDB", "11.3.2-MariaDB", "11.5.2-MariaDB", "11.7.2-MariaDB", "5.5.5-10.6.18-MariaDB"] {
            assert_eq!(server_flavor(version, ""), None, "{version}");
        }
        // The prefix is MariaDB's only: a MySQL 5.5.5 stays a MySQL 5.5.
        assert_eq!(server_flavor("5.5.5-8.4.3", "MySQL Community Server - GPL"), None);
        assert_eq!(server_flavor("v.8.4.1", "homebrew"), Some("mysql"));
    }

    #[test]
    fn backup_versions_name_supported_lines() {
        // `--version` of the Homebrew clients of each long-term MariaDB line.
        let tools = [
            ("mariadb-dump  Ver 10.19 Distrib 10.11.20-MariaDB, for osx10.23 (arm64)", "10.11.20"),
            ("/opt/homebrew/opt/mariadb@11.4/bin/mariadb-dump from 11.4.14-MariaDB, client 10.19 for osx10.23 (arm64)", "11.4.14"),
            ("/opt/homebrew/opt/mariadb@11.8/bin/mariadb from 11.8.10-MariaDB, client 15.2 for osx10.23 (arm64)", "11.8.10"),
            ("mariadb-dump  Ver 10.19 Distrib 10.6.21-MariaDB, for Linux (x86_64)", ""),
            ("mariadb from 11.7.2-MariaDB, client 15.2 for Linux (x86_64)", ""),
        ];
        for (text, release) in tools {
            assert_eq!(backup_version(text, "mariadb"), release, "{text}");
            assert_eq!(backup_version(text, "mysql"), "", "{text}");
        }
        assert_eq!(backup_version("5.5.5-10.11.20-MariaDB-log", "mariadb"), "10.11.20");
        assert_eq!(backup_version("mysqldump  Ver 8.4.13 for macos15.7 on arm64 (Homebrew)", "mysql"), "8.4.13");
    }

    #[test]
    fn server_errors_map_as_in_go() {
        let server = |number| Error::Server { number, state: String::new(), message: String::new() };
        assert_eq!(server(1045).issue(), Issue::AuthenticationFailed);
        assert_eq!(server(1044).issue(), Issue::PermissionDenied);
        assert_eq!(server(1064).issue(), Issue::SyntaxError);
        assert_eq!(server(3159).issue(), Issue::TlsFailed);
        assert_eq!(server(1049).issue(), Issue::ConnectionFailed);
        assert_eq!(server(1146).issue(), Issue::Failed);
    }
}
