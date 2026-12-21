//! A TDS 7.4 client for SQL Server, speaking it as go-mssqldb does for the Go driver (`openSQLServer`): TCP only,
//! encryption required, the TLS handshake carried in PRELOGIN packets and every packet after it inside TLS, and SQL
//! authentication with the application name "Dataflect Database Manager" and the workstation "Dataflect".

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

/// The packet size until the server names another (go-mssqldb's `defaultPacketSize`).
const DEFAULT_PACKET_SIZE: usize = 4096;
const HEADER: usize = 8;
/// The read buffer of go-mssqldb: a packet larger than this is refused.
const MAX_PACKET_SIZE: usize = 32767;
/// The dial budget (`DialTimeout`).
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
/// The largest PLP value go-mssqldb accepts with a declared length (`_MAX_PLP_LEN`, 2 GiB - 1).
const MAX_PLP: u64 = (1 << 31) - 1;

const SQL_BATCH: u8 = 1;
const RPC: u8 = 3;
const TRANSACTION_MANAGER: u8 = 14;
const REPLY: u8 = 4;
const LOGIN7: u8 = 16;
const PRELOGIN: u8 = 18;

const TDS74: u32 = 0x7400_0004;
/// go-mssqldb's version as it sends it (`getDriverVersion("v1.12.0")`).
const CLIENT_VERSION: u32 = 0x010C_0000;
const APPLICATION: &str = "Dataflect Database Manager";
const WORKSTATION: &str = "Dataflect";
const INTERFACE: &str = "dataflect";

/// A failure of the connection or of a request on it.
#[derive(Debug)]
pub(crate) enum Error {
    /// The TLS settings, the handshake, a server that would not encrypt, or a connection that reports no verified
    /// handshake: go-mssqldb's `TLS Handshake failed:` and `server does not support encryption`.
    Tls,
    /// The network: no connection, a closed socket or a read or write that failed.
    Io(std::io::Error),
    /// A malformed or unexpected reply: go-mssqldb's bad-stream errors.
    Protocol,
    /// An error the server reported, the last before the DONE token that ended the request (`getError`).
    Server(ServerError),
    /// The server asked the client to reconnect elsewhere, which the Go driver's dialer refuses.
    Routed,
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// An ERROR token.
#[derive(Debug, Clone)]
pub(crate) struct ServerError {
    pub number: i32,
    pub class: u8,
    pub message: String,
}

// ---------------------------------------------------------------------------------------------------------------
// The transport: PRELOGIN framing during the TLS handshake, then TLS straight over the socket.

/// The socket under TLS. During the handshake every TLS record goes in PRELOGIN packets, as go-mssqldb's
/// `tlsHandshakeConn` sends them; afterwards TLS records go over the socket as they are.
struct Framed {
    tcp: TcpStream,
    handshake: bool,
    /// Handshake bytes written but not yet sent in a packet.
    pending: Vec<u8>,
    /// The packets being sent: written out before anything else.
    outgoing: Vec<u8>,
    sent: usize,
    /// The handshake packet being read: its header, and how much of its payload is left.
    header: [u8; HEADER],
    header_read: usize,
    remaining: usize,
}

impl Framed {
    fn new(tcp: TcpStream) -> Self {
        Self { tcp, handshake: true, pending: Vec::new(), outgoing: Vec::new(), sent: 0, header: [0; HEADER], header_read: 0, remaining: 0 }
    }

    /// Frames the pending handshake bytes as one PRELOGIN message of packets.
    fn frame_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let body = DEFAULT_PACKET_SIZE - HEADER;
        let chunks: Vec<&[u8]> = self.pending.chunks(body).collect();
        for (index, chunk) in chunks.iter().enumerate() {
            let last = index + 1 == chunks.len();
            self.outgoing.extend_from_slice(&header(PRELOGIN, last, chunk.len(), index + 1));
            self.outgoing.extend_from_slice(chunk);
        }
        self.pending.clear();
    }

    /// Sends what is framed.
    fn poll_send(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        while self.sent < self.outgoing.len() {
            let written = ready!(Pin::new(&mut self.tcp).poll_write(cx, &self.outgoing[self.sent..]))?;
            if written == 0 {
                return Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
            }
            self.sent += written;
        }
        self.outgoing.clear();
        self.sent = 0;
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for Framed {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if !this.handshake {
            return Pin::new(&mut this.tcp).poll_read(cx, buf);
        }
        // A read ends what was written as a packet first (`tlsHandshakeConn.Read`).
        this.frame_pending();
        ready!(this.poll_send(cx))?;
        while this.remaining == 0 {
            while this.header_read < HEADER {
                let mut header = ReadBuf::new(&mut this.header[this.header_read..]);
                ready!(Pin::new(&mut this.tcp).poll_read(cx, &mut header))?;
                let read = header.filled().len();
                if read == 0 {
                    return Poll::Ready(Err(std::io::ErrorKind::UnexpectedEof.into()));
                }
                this.header_read += read;
            }
            this.header_read = 0;
            // Older servers answer with a reply packet instead of a PRELOGIN one.
            if this.header[0] != PRELOGIN && this.header[0] != REPLY {
                return Poll::Ready(Err(std::io::Error::other("unexpected handshake packet")));
            }
            let size = usize::from(u16::from_be_bytes([this.header[2], this.header[3]]));
            if !(HEADER..=MAX_PACKET_SIZE).contains(&size) {
                return Poll::Ready(Err(std::io::Error::other("invalid handshake packet size")));
            }
            this.remaining = size - HEADER;
        }
        let limit = this.remaining.min(buf.remaining());
        let mut part = ReadBuf::new(buf.initialize_unfilled_to(limit));
        ready!(Pin::new(&mut this.tcp).poll_read(cx, &mut part))?;
        let read = part.filled().len();
        if read == 0 {
            return Poll::Ready(Err(std::io::ErrorKind::UnexpectedEof.into()));
        }
        buf.advance(read);
        this.remaining -= read;
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Framed {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if this.handshake {
            this.pending.extend_from_slice(data);
            return Poll::Ready(Ok(data.len()));
        }
        Pin::new(&mut this.tcp).poll_write(cx, data)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.handshake {
            this.frame_pending();
            ready!(this.poll_send(cx))?;
        }
        Pin::new(&mut this.tcp).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().tcp).poll_shutdown(cx)
    }
}

fn header(kind: u8, last: bool, payload: usize, sequence: usize) -> [u8; HEADER] {
    let size = u16::try_from(payload + HEADER).unwrap_or(u16::MAX).to_be_bytes();
    // go-mssqldb counts packets from 1 and lets the byte wrap.
    [kind, u8::from(last), size[0], size[1], 0, 0, sequence as u8, 0]
}

// ---------------------------------------------------------------------------------------------------------------
// Types and values.

/// A column's TYPE_INFO, as `readTypeInfo` reads it.
#[derive(Debug, Clone)]
pub(crate) struct TypeInfo {
    pub id: u8,
    /// The declared size: fixed, byte, short (0xFFFF for a PLP type) or long length.
    pub size: u32,
    pub precision: u8,
    pub scale: u8,
    pub collation: Option<[u8; 5]>,
    /// The type name of a CLR type.
    udt: String,
    kind: Kind,
}

impl TypeInfo {
    /// The column's type as go-mssqldb names it (`makeGoLangTypeName`); empty for the types it has no name for.
    pub(crate) fn database_type_name(&self) -> String {
        let sized = |four: &str, eight: &str| if self.size == 4 { four.to_owned() } else { eight.to_owned() };
        match self.id {
            ty::INT1 => "TINYINT".into(),
            ty::INT2 => "SMALLINT".into(),
            ty::INT4 => "INT".into(),
            ty::INT8 => "BIGINT".into(),
            ty::FLT4 => "REAL".into(),
            ty::INTN => match self.size {
                1 => "TINYINT".into(),
                2 => "SMALLINT".into(),
                4 => "INT".into(),
                _ => "BIGINT".into(),
            },
            ty::FLT8 => "FLOAT".into(),
            ty::FLTN => sized("REAL", "FLOAT"),
            ty::BIGVARBIN => "VARBINARY".into(),
            ty::VARCHAR | ty::BIGVARCHAR => "VARCHAR".into(),
            ty::NVARCHAR => "NVARCHAR".into(),
            ty::BIT | ty::BITN => "BIT".into(),
            ty::DECIMALN | ty::NUMERICN => "DECIMAL".into(),
            ty::MONEY4 => "SMALLMONEY".into(),
            ty::MONEY => "MONEY".into(),
            ty::MONEYN => sized("SMALLMONEY", "MONEY"),
            ty::DATETIM4 => "SMALLDATETIME".into(),
            ty::DATETIME => "DATETIME".into(),
            ty::DATETIMEN => sized("SMALLDATETIME", "DATETIME"),
            ty::DATETIME2N => "DATETIME2".into(),
            ty::DATEN => "DATE".into(),
            ty::TIMEN => "TIME".into(),
            ty::DATETIMEOFFSETN => "DATETIMEOFFSET".into(),
            ty::BIGCHAR => "CHAR".into(),
            ty::NCHAR => "NCHAR".into(),
            ty::GUID => "UNIQUEIDENTIFIER".into(),
            ty::XML => "XML".into(),
            ty::TEXT => "TEXT".into(),
            ty::NTEXT => "NTEXT".into(),
            ty::IMAGE => "IMAGE".into(),
            ty::VARIANT => "SQL_VARIANT".into(),
            ty::BIGBINARY => "BINARY".into(),
            ty::UDT => self.udt.to_uppercase(),
            _ => String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Fixed,
    /// A one-byte length before the value; DATE always has three bytes.
    ByteLength,
    ShortLength,
    Plp,
    /// TEXT, NTEXT and IMAGE: a text pointer, a timestamp and a four-byte length.
    LongLength,
    Variant,
}

pub(crate) mod ty {
    pub const NULL: u8 = 0x1F;
    pub const INT1: u8 = 0x30;
    pub const BIT: u8 = 0x32;
    pub const INT2: u8 = 0x34;
    pub const INT4: u8 = 0x38;
    pub const DATETIM4: u8 = 0x3A;
    pub const FLT4: u8 = 0x3B;
    pub const MONEY: u8 = 0x3C;
    pub const DATETIME: u8 = 0x3D;
    pub const FLT8: u8 = 0x3E;
    pub const MONEY4: u8 = 0x7A;
    pub const INT8: u8 = 0x7F;
    pub const GUID: u8 = 0x24;
    pub const INTN: u8 = 0x26;
    pub const DECIMAL: u8 = 0x37;
    pub const NUMERIC: u8 = 0x3F;
    pub const BITN: u8 = 0x68;
    pub const DECIMALN: u8 = 0x6A;
    pub const NUMERICN: u8 = 0x6C;
    pub const FLTN: u8 = 0x6D;
    pub const MONEYN: u8 = 0x6E;
    pub const DATETIMEN: u8 = 0x6F;
    pub const DATEN: u8 = 0x28;
    pub const TIMEN: u8 = 0x29;
    pub const DATETIME2N: u8 = 0x2A;
    pub const DATETIMEOFFSETN: u8 = 0x2B;
    pub const CHAR: u8 = 0x2F;
    pub const VARCHAR: u8 = 0x27;
    pub const BINARY: u8 = 0x2D;
    pub const VARBINARY: u8 = 0x25;
    pub const BIGVARBIN: u8 = 0xA5;
    pub const BIGVARCHAR: u8 = 0xA7;
    pub const BIGBINARY: u8 = 0xAD;
    pub const BIGCHAR: u8 = 0xAF;
    pub const NVARCHAR: u8 = 0xE7;
    pub const NCHAR: u8 = 0xEF;
    pub const XML: u8 = 0xF1;
    pub const UDT: u8 = 0xF0;
    pub const TEXT: u8 = 0x23;
    pub const IMAGE: u8 = 0x22;
    pub const NTEXT: u8 = 0x63;
    pub const VARIANT: u8 = 0x62;
}

/// A value as go-mssqldb hands it to database/sql: integers as `int64`, floats as `float64`, decimals and money as
/// the bytes of their decimal text, unique identifiers and binary data as bytes, date and time types as `time.Time`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    /// A Go string from single-byte text whose collation has no code page: its bytes as they came, perhaps not UTF-8.
    Chars(Vec<u8>),
    Bytes(Vec<u8>),
    Time(Time),
}

impl Value {
    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
}

/// A `time.Time`: the wall clock in seconds since 1970-01-01 and nanoseconds, in a zone `offset` seconds east of
/// UTC. go-mssqldb reads every type without an offset in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Time {
    pub seconds: i64,
    pub nanos: u32,
    pub offset: i32,
}

/// Days from 0001-01-01 to 1970-01-01, and from 1900-01-01 to 1970-01-01.
const DAYS_FROM_YEAR_ONE: i64 = 719_162;
const DAYS_FROM_1900: i64 = 25_567;

impl Time {
    fn new(days_since_1970: i64, seconds: i64, nanos: u32, offset: i32) -> Self {
        Self { seconds: days_since_1970 * 86_400 + seconds, nanos, offset }
    }

    /// The year of the wall clock.
    pub(crate) fn year(&self) -> i128 {
        crate::values::civil_from_days(i128::from(self.seconds.div_euclid(86_400))).0
    }

    /// Go's `Format(time.RFC3339Nano)`.
    pub(crate) fn rfc3339(&self) -> String {
        let days = self.seconds.div_euclid(86_400);
        let time = self.seconds.rem_euclid(86_400);
        let (year, month, day) = crate::values::civil_from_days(i128::from(days));
        let mut text = if year < 0 { format!("-{:04}", -year) } else { format!("{year:04}") };
        text.push_str(&format!("-{month:02}-{day:02}T{:02}:{:02}:{:02}", time / 3600, time % 3600 / 60, time % 60));
        if self.nanos != 0 {
            let digits = format!("{:09}", self.nanos);
            text.push('.');
            text.push_str(digits.trim_end_matches('0'));
        }
        if self.offset == 0 {
            text.push('Z');
        } else {
            let minutes = self.offset.abs() / 60;
            text.push_str(&format!("{}{:02}:{:02}", if self.offset < 0 { '-' } else { '+' }, minutes / 60, minutes % 60));
        }
        text
    }
}

/// A result column.
#[derive(Debug, Clone)]
pub(crate) struct Column {
    pub name: String,
    pub user_type: u32,
    pub flags: u16,
    pub info: TypeInfo,
}

/// What a request's reply holds, one token at a time.
#[derive(Debug)]
pub(crate) enum Token {
    Columns(Arc<Vec<Column>>),
    Row(Vec<Value>),
    /// DONE, DONEPROC or DONEINPROC: whether more results follow, and the row count when it is set.
    Done {
        more: bool,
        count: Option<u64>,
        error: bool,
        attention: bool,
    },
    ReturnStatus(i32),
}

/// An argument as go-mssqldb types a Go value (`makeParam`): a string as `nvarchar`, an `int64` as `bigint`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Param<'a> {
    Text(&'a str),
    Int(i64),
    Float(f64),
    Real(f32),
    Bool(bool),
    /// A NULL as go-mssqldb sends `nil`: an untyped NULL declared `nvarchar(1)`.
    Null,
    /// `[]byte`: `varbinary`.
    Bytes(&'a [u8]),
}

impl Param<'_> {
    /// `makeDecl`: `nvarchar(max)` for an empty or long text, which goes as a PLP value.
    fn declaration(&self) -> String {
        match self {
            Self::Text(text) => {
                let size = text.encode_utf16().count() * 2;
                if size == 0 || size > 8000 { "nvarchar(max)".into() } else { format!("nvarchar({})", size / 2) }
            }
            Self::Int(_) => "bigint".into(),
            Self::Float(_) => "float".into(),
            Self::Real(_) => "real".into(),
            Self::Bool(_) => "bit".into(),
            Self::Null => "nvarchar(1)".into(),
            Self::Bytes(bytes) => {
                if bytes.is_empty() || bytes.len() > 8000 {
                    "varbinary(max)".into()
                } else {
                    format!("varbinary({})", bytes.len())
                }
            }
        }
    }

    /// The parameter in an RPC request: its name, no flags, its TYPE_INFO and its value (`sendRpc`).
    fn encode(&self, name: &str, out: &mut Vec<u8>) {
        let name16 = utf16(name);
        out.push((name16.len() / 2) as u8);
        out.extend(name16);
        out.push(0);
        match self {
            Self::Text(text) => {
                let bytes = utf16(text);
                out.push(ty::NVARCHAR);
                // A zero collation, as go-mssqldb leaves it.
                if bytes.is_empty() || bytes.len() > 8000 {
                    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
                    out.extend_from_slice(&[0; 5]);
                    out.extend_from_slice(&(u64::MAX - 1).to_le_bytes());
                    if !bytes.is_empty() {
                        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                        out.extend(bytes);
                    }
                    out.extend_from_slice(&0u32.to_le_bytes());
                } else {
                    out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
                    out.extend_from_slice(&[0; 5]);
                    out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
                    out.extend(bytes);
                }
            }
            Self::Int(value) => {
                out.extend_from_slice(&[ty::INTN, 8, 8]);
                out.extend_from_slice(&value.to_le_bytes());
            }
            Self::Float(value) => {
                out.extend_from_slice(&[ty::FLTN, 8, 8]);
                out.extend_from_slice(&value.to_bits().to_le_bytes());
            }
            Self::Real(value) => {
                out.extend_from_slice(&[ty::FLTN, 4, 4]);
                out.extend_from_slice(&value.to_bits().to_le_bytes());
            }
            Self::Bool(value) => out.extend_from_slice(&[ty::BITN, 1, 1, u8::from(*value)]),
            Self::Null => out.push(ty::NULL),
            Self::Bytes(bytes) => {
                out.push(ty::BIGVARBIN);
                if bytes.is_empty() || bytes.len() > 8000 {
                    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
                    out.extend_from_slice(&(u64::MAX - 1).to_le_bytes());
                    if !bytes.is_empty() {
                        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                        out.extend_from_slice(bytes);
                    }
                    out.extend_from_slice(&0u32.to_le_bytes());
                } else {
                    out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
                    out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
                    out.extend_from_slice(bytes);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The connection.

/// The negotiated TLS version and cipher suite, for connection diagnostics.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Handshake {
    pub version: rustls::ProtocolVersion,
    pub cipher: rustls::CipherSuite,
}

impl Handshake {
    /// Go's `tls.VersionName`.
    pub(crate) fn version_name(&self) -> String {
        match self.version {
            rustls::ProtocolVersion::TLSv1_2 => "TLS 1.2".into(),
            rustls::ProtocolVersion::TLSv1_3 => "TLS 1.3".into(),
            other => format!("0x{:04X}", u16::from(other)),
        }
    }

    /// Go's `tls.CipherSuiteName`.
    pub(crate) fn cipher_name(&self) -> String {
        let name = format!("{:?}", self.cipher);
        match name.strip_prefix("TLS13_") {
            Some(rest) => format!("TLS_{rest}"),
            None if name.starts_with("TLS_") => name,
            None => format!("0x{:04X}", u16::from(self.cipher)),
        }
    }
}

pub(crate) struct Settings<'a> {
    pub host: &'a str,
    pub port: u16,
    pub database: &'a str,
    pub user: &'a str,
    pub password: &'a str,
    pub tls: Arc<rustls::ClientConfig>,
    pub server_name: rustls::pki_types::ServerName<'static>,
}

pub(crate) struct Conn {
    stream: tokio_rustls::client::TlsStream<Framed>,
    packet_size: usize,
    /// The transaction descriptor the server last named, sent in every request's headers.
    transaction: u64,
    pub handshake: Handshake,
    /// The current reply: its bytes so far, how far they are read, and whether its last packet has arrived.
    input: Vec<u8>,
    position: usize,
    last: bool,
    columns: Arc<Vec<Column>>,
    /// Errors since the last DONE token.
    errors: Vec<ServerError>,
}

impl Conn {
    /// Connects, negotiates encryption, completes a verified TLS handshake and logs in (go-mssqldb's `connect`).
    pub(crate) async fn connect(settings: &Settings<'_>) -> Result<Self, Error> {
        let address = match settings.host.parse::<std::net::IpAddr>() {
            Ok(address) => std::net::SocketAddr::new(address, settings.port).to_string(),
            Err(_) => format!("{}:{}", settings.host, settings.port),
        };
        let tcp = match tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(address)).await {
            Ok(result) => result?,
            Err(_) => return Err(Error::Io(std::io::ErrorKind::TimedOut.into())),
        };
        let _ = tcp.set_nodelay(true);
        let mut framed = Framed::new(tcp);
        prelogin(&mut framed.tcp).await?;
        let connector = tokio_rustls::TlsConnector::from(settings.tls.clone());
        // Any failure inside the handshake, even of the network, is a TLS failure there.
        let mut stream = connector.connect(settings.server_name.clone(), framed).await.map_err(|_| Error::Tls)?;
        {
            let (framed, _) = stream.get_mut();
            framed.frame_pending();
            std::future::poll_fn(|cx| framed.poll_send(cx)).await.map_err(|_| Error::Tls)?;
            framed.handshake = false;
        }
        let (_, session) = stream.get_ref();
        let handshake = match (session.protocol_version(), session.negotiated_cipher_suite()) {
            (Some(version), Some(cipher)) => Handshake { version, cipher: cipher.suite() },
            _ => return Err(Error::Tls),
        };
        let mut conn = Self {
            stream,
            packet_size: DEFAULT_PACKET_SIZE,
            transaction: 0,
            handshake,
            input: Vec::new(),
            position: 0,
            last: true,
            columns: Arc::new(Vec::new()),
            errors: Vec::new(),
        };
        conn.login(settings).await?;
        Ok(conn)
    }

    async fn login(&mut self, settings: &Settings<'_>) -> Result<(), Error> {
        let message = login7(settings, self.packet_size);
        self.send(LOGIN7, &message).await?;
        self.begin_reply().await?;
        let mut acknowledged = false;
        let mut routed = false;
        loop {
            let token = self.byte().await?;
            match token {
                0xAD => {
                    let length = self.u16().await?;
                    self.skip(usize::from(length)).await?;
                    acknowledged = true;
                }
                0xE3 => routed |= self.environment_change().await?,
                0xAA => {
                    let error = self.message().await?;
                    self.errors.push(error);
                }
                0xAB => {
                    self.message().await?;
                }
                0xAE => self.feature_ack().await?,
                0xFD..=0xFF => {
                    let (status, _, _) = self.done().await?;
                    let errors = std::mem::take(&mut self.errors);
                    if status & 0x100 != 0 || status & 0x2 != 0 || !errors.is_empty() {
                        return Err(Error::Server(errors.last().cloned().unwrap_or(ServerError { number: 0, class: 0, message: String::new() })));
                    }
                    if status & 0x1 == 0 {
                        break;
                    }
                }
                _ => return Err(Error::Protocol),
            }
        }
        if !self.at_end() {
            return Err(Error::Protocol);
        }
        if routed {
            return Err(Error::Routed);
        }
        if !acknowledged {
            return Err(Error::Protocol);
        }
        Ok(())
    }

    /// Sends a SQL batch (`sendSqlBatch72`).
    pub(crate) async fn batch(&mut self, sql: &str) -> Result<(), Error> {
        let mut message = self.headers();
        message.extend(utf16(sql));
        self.send(SQL_BATCH, &message).await?;
        self.begin_reply().await
    }

    /// Sends a statement as database/sql does through go-mssqldb (`sendQuery`): a SQL batch without arguments,
    /// otherwise `sp_executesql` with the statement, the declarations and the named arguments.
    pub(crate) async fn query(&mut self, sql: &str, arguments: &[(&str, Param<'_>)]) -> Result<(), Error> {
        if arguments.is_empty() {
            return self.batch(sql).await;
        }
        let mut message = self.headers();
        // sp_executesql by its number, without options.
        message.extend_from_slice(&0xFFFFu16.to_le_bytes());
        message.extend_from_slice(&10u16.to_le_bytes());
        message.extend_from_slice(&0u16.to_le_bytes());
        let declarations: Vec<String> = arguments.iter().map(|(name, value)| format!("@{name} {}", value.declaration())).collect();
        Param::Text(sql).encode("", &mut message);
        Param::Text(&declarations.join(",")).encode("", &mut message);
        for (name, value) in arguments {
            value.encode(&format!("@{name}"), &mut message);
        }
        self.send(RPC, &message).await?;
        self.begin_reply().await
    }

    /// Begins a serializable transaction with a transaction manager request, as `BeginTx` does (`sendBeginXact`),
    /// and reads the reply. The server must name the new transaction.
    pub(crate) async fn begin_serializable(&mut self) -> Result<(), Error> {
        let mut message = self.headers();
        message.extend_from_slice(&5u16.to_le_bytes());
        // The serializable isolation level and an empty transaction name.
        message.extend_from_slice(&[4, 0]);
        self.send(TRANSACTION_MANAGER, &message).await?;
        self.begin_reply().await?;
        while self.next().await?.is_some() {}
        if self.transaction == 0 {
            return Err(Error::Protocol);
        }
        Ok(())
    }

    /// Commits the transaction (`sendCommitXact`) and reads the reply.
    pub(crate) async fn commit(&mut self) -> Result<(), Error> {
        // A transaction the server already ended cannot be committed (`checkServerAbortedTransaction`).
        if self.transaction == 0 {
            return Err(Error::Protocol);
        }
        let mut message = self.headers();
        message.extend_from_slice(&7u16.to_le_bytes());
        // An empty transaction name and no flags.
        message.extend_from_slice(&[0, 0]);
        self.send(TRANSACTION_MANAGER, &message).await?;
        self.begin_reply().await?;
        while self.next().await?.is_some() {}
        Ok(())
    }

    /// The ALL_HEADERS of a request: the transaction descriptor and one outstanding request.
    fn headers(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(22);
        out.extend_from_slice(&22u32.to_le_bytes());
        out.extend_from_slice(&18u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&self.transaction.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out
    }

    /// The next token of the reply that matters to the caller, or `None` after its final DONE. An error the server
    /// reported ends the reply with [`Error::Server`] at the DONE token after it, as go-mssqldb reports it.
    pub(crate) async fn next(&mut self) -> Result<Option<Token>, Error> {
        loop {
            if self.at_end() {
                return Ok(None);
            }
            let token = self.byte().await?;
            match token {
                0x81 => {
                    let columns = self.column_metadata().await?;
                    self.columns = Arc::new(columns);
                    return Ok(Some(Token::Columns(self.columns.clone())));
                }
                0xD1 => {
                    let columns = self.columns.clone();
                    let mut row = Vec::with_capacity(columns.len());
                    for column in columns.iter() {
                        row.push(self.value(&column.info).await?);
                    }
                    return Ok(Some(Token::Row(row)));
                }
                0xD2 => {
                    let columns = self.columns.clone();
                    let bitmap = self.take(columns.len().div_ceil(8)).await?;
                    let mut row = Vec::with_capacity(columns.len());
                    for (index, column) in columns.iter().enumerate() {
                        if bitmap[index / 8] & (1 << (index % 8)) != 0 {
                            row.push(Value::Null);
                        } else {
                            row.push(self.value(&column.info).await?);
                        }
                    }
                    return Ok(Some(Token::Row(row)));
                }
                0xFD..=0xFF => {
                    let (status, _, count) = self.done().await?;
                    let errors = std::mem::take(&mut self.errors);
                    if status & 0x100 != 0 {
                        self.discard().await;
                        return Err(Error::Server(errors.last().cloned().unwrap_or(ServerError { number: 0, class: 0, message: String::new() })));
                    }
                    if token == 0xFD && (status & 0x2 != 0 || !errors.is_empty()) {
                        self.discard().await;
                        return Err(Error::Server(errors.last().cloned().unwrap_or(ServerError { number: 0, class: 0, message: String::new() })));
                    }
                    // A parameterized statement runs in `sp_executesql`: its errors arrive before the DONEPROC that ends
                    // the call, and a reply that drops them would read as an empty result.
                    if token == 0xFE && !errors.is_empty() {
                        self.discard().await;
                        return Err(Error::Server(errors.last().cloned().unwrap_or(ServerError { number: 0, class: 0, message: String::new() })));
                    }
                    if token == 0xFF && !errors.is_empty() {
                        // An error inside a procedure is reported when its DONEPROC or the final DONE arrives.
                        self.errors = errors;
                        continue;
                    }
                    let more = status & 0x1 != 0;
                    return Ok(Some(Token::Done {
                        more,
                        count: (status & 0x10 != 0).then_some(count),
                        error: status & 0x2 != 0,
                        attention: status & 0x20 != 0,
                    }));
                }
                0x79 => {
                    let status = self.i32().await?;
                    return Ok(Some(Token::ReturnStatus(status)));
                }
                0xAA => {
                    let error = self.message().await?;
                    self.errors.push(error);
                }
                0xAB => {
                    self.message().await?;
                }
                0xE3 => {
                    if self.environment_change().await? {
                        return Err(Error::Routed);
                    }
                }
                0xA9 => {
                    let length = self.u16().await?;
                    self.skip(usize::from(length)).await?;
                }
                0xAC => self.return_value().await?,
                0xE4 => {
                    let length = self.u32().await?;
                    self.skip(length as usize).await?;
                }
                _ => return Err(Error::Protocol),
            }
        }
    }

    /// Reads the rest of the reply without looking at it.
    async fn discard(&mut self) {
        while !self.last {
            if self.read_packet().await.is_err() {
                return;
            }
        }
        self.position = self.input.len();
    }

    /// Ends the session politely: the server notices the closed socket either way.
    pub(crate) async fn close(mut self) {
        let _ = tokio::time::timeout(Duration::from_millis(200), self.stream.shutdown()).await;
    }

    // -- Writing.

    /// Sends a message as packets of the negotiated size, each in one write so it travels in one TLS record.
    async fn send(&mut self, kind: u8, message: &[u8]) -> Result<(), Error> {
        let body = self.packet_size - HEADER;
        let chunks: Vec<&[u8]> = if message.is_empty() { vec![&[][..]] } else { message.chunks(body).collect() };
        let mut packet = Vec::with_capacity(self.packet_size);
        for (index, chunk) in chunks.iter().enumerate() {
            packet.clear();
            packet.extend_from_slice(&header(kind, index + 1 == chunks.len(), chunk.len(), index + 1));
            packet.extend_from_slice(chunk);
            self.stream.write_all(&packet).await?;
            self.stream.flush().await?;
        }
        Ok(())
    }

    // -- Reading.

    async fn begin_reply(&mut self) -> Result<(), Error> {
        self.input.clear();
        self.position = 0;
        self.last = false;
        self.errors.clear();
        self.read_packet().await
    }

    async fn read_packet(&mut self) -> Result<(), Error> {
        let mut header = [0u8; HEADER];
        self.stream.read_exact(&mut header).await?;
        let size = usize::from(u16::from_be_bytes([header[2], header[3]]));
        if size < HEADER || size > MAX_PACKET_SIZE.max(self.packet_size) {
            return Err(Error::Protocol);
        }
        if header[0] != REPLY {
            return Err(Error::Protocol);
        }
        if self.position > 0 {
            self.input.drain(..self.position);
            self.position = 0;
        }
        let start = self.input.len();
        self.input.resize(start + size - HEADER, 0);
        self.stream.read_exact(&mut self.input[start..]).await?;
        self.last = header[1] != 0;
        Ok(())
    }

    fn at_end(&self) -> bool {
        self.last && self.position == self.input.len()
    }

    async fn need(&mut self, count: usize) -> Result<(), Error> {
        while self.input.len() - self.position < count {
            if self.last {
                return Err(Error::Protocol);
            }
            self.read_packet().await?;
        }
        Ok(())
    }

    async fn take(&mut self, count: usize) -> Result<Vec<u8>, Error> {
        // A huge declared length is read packet by packet, never allocated ahead.
        let mut out = Vec::with_capacity(count.min(1 << 16));
        let mut left = count;
        while left > 0 {
            if self.position == self.input.len() {
                self.need(1).await?;
            }
            let available = (self.input.len() - self.position).min(left);
            out.extend_from_slice(&self.input[self.position..self.position + available]);
            self.position += available;
            left -= available;
        }
        Ok(out)
    }

    async fn skip(&mut self, count: usize) -> Result<(), Error> {
        let mut left = count;
        while left > 0 {
            if self.position == self.input.len() {
                self.need(1).await?;
            }
            let available = (self.input.len() - self.position).min(left);
            self.position += available;
            left -= available;
        }
        Ok(())
    }

    async fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        self.need(N).await?;
        let mut out = [0u8; N];
        out.copy_from_slice(&self.input[self.position..self.position + N]);
        self.position += N;
        Ok(out)
    }

    async fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.array::<1>().await?[0])
    }

    async fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(self.array().await?))
    }

    async fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.array().await?))
    }

    async fn i32(&mut self) -> Result<i32, Error> {
        Ok(i32::from_le_bytes(self.array().await?))
    }

    async fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.array().await?))
    }

    /// B_VARCHAR: a one-byte length in characters, then UTF-16.
    async fn b_varchar(&mut self) -> Result<String, Error> {
        let length = usize::from(self.byte().await?);
        Ok(ucs2(&self.take(length * 2).await?))
    }

    /// US_VARCHAR: a two-byte length in characters, then UTF-16.
    async fn us_varchar(&mut self) -> Result<String, Error> {
        let length = usize::from(self.u16().await?);
        Ok(ucs2(&self.take(length * 2).await?))
    }

    /// An ERROR or INFO token (`parseError72`).
    async fn message(&mut self) -> Result<ServerError, Error> {
        let _length = self.u16().await?;
        let number = self.i32().await?;
        let _state = self.byte().await?;
        let class = self.byte().await?;
        let message = self.us_varchar().await?;
        let _server = self.b_varchar().await?;
        let _procedure = self.b_varchar().await?;
        let _line = self.i32().await?;
        Ok(ServerError { number, class, message })
    }

    /// DONE, DONEPROC or DONEINPROC: status, current command and row count.
    async fn done(&mut self) -> Result<(u16, u16, u64), Error> {
        let status = self.u16().await?;
        let command = self.u16().await?;
        let count = self.u64().await?;
        Ok((status, command, count))
    }

    /// An ENVCHANGE token. Applies the packet size and the transaction, and tells whether it routes elsewhere.
    async fn environment_change(&mut self) -> Result<bool, Error> {
        let length = usize::from(self.u16().await?);
        let body = self.take(length).await?;
        let Some((&kind, rest)) = body.split_first() else {
            return Err(Error::Protocol);
        };
        match kind {
            4 => {
                let (new, _) = b_varchar_at(rest).ok_or(Error::Protocol)?;
                if let Ok(size) = new.parse::<usize>()
                    && (512..=MAX_PACKET_SIZE).contains(&size)
                {
                    self.packet_size = size;
                }
            }
            8 => {
                // BEGIN TRANSACTION: the new descriptor, a one-byte length then the value.
                let length = usize::from(*rest.first().ok_or(Error::Protocol)?);
                let value = rest.get(1..1 + length).ok_or(Error::Protocol)?;
                if value.len() == 8 {
                    self.transaction = u64::from_le_bytes(value.try_into().map_err(|_| Error::Protocol)?);
                }
            }
            9 | 10 | 17 => self.transaction = 0,
            20 => return Ok(true),
            _ => {}
        }
        Ok(false)
    }

    /// A FEATUREEXTACK token: features and their data until the terminator.
    async fn feature_ack(&mut self) -> Result<(), Error> {
        loop {
            let feature = self.byte().await?;
            if feature == 0xFF {
                return Ok(());
            }
            let length = self.u32().await?;
            self.skip(length as usize).await?;
        }
    }

    /// A RETURNVALUE token, read and dropped: the reads here use no output parameters.
    async fn return_value(&mut self) -> Result<(), Error> {
        let _ordinal = self.u16().await?;
        let _name = self.b_varchar().await?;
        let _status = self.byte().await?;
        let _user_type = self.u32().await?;
        let _flags = self.u16().await?;
        let id = self.byte().await?;
        let info = self.type_info(id).await?;
        self.value(&info).await?;
        Ok(())
    }

    /// COLMETADATA (`parseColMetadata72`).
    async fn column_metadata(&mut self) -> Result<Vec<Column>, Error> {
        let count = self.u16().await?;
        if count == 0xFFFF {
            return Ok(Vec::new());
        }
        let mut columns = Vec::with_capacity(usize::from(count));
        for _ in 0..count {
            let user_type = self.u32().await?;
            let flags = self.u16().await?;
            let id = self.byte().await?;
            let info = self.type_info(id).await?;
            let name = self.b_varchar().await?;
            columns.push(Column { name, user_type, flags, info });
        }
        Ok(columns)
    }

    /// TYPE_INFO (`readTypeInfo`, `readVarLen`).
    async fn type_info(&mut self, id: u8) -> Result<TypeInfo, Error> {
        let mut info = TypeInfo { id, size: 0, precision: 0, scale: 0, collation: None, udt: String::new(), kind: Kind::Fixed };
        match id {
            ty::NULL => info.size = 0,
            ty::INT1 | ty::BIT => info.size = 1,
            ty::INT2 => info.size = 2,
            ty::INT4 | ty::DATETIM4 | ty::FLT4 | ty::MONEY4 => info.size = 4,
            ty::MONEY | ty::DATETIME | ty::FLT8 | ty::INT8 => info.size = 8,
            ty::DATEN => {
                info.size = 3;
                info.kind = Kind::ByteLength;
            }
            ty::TIMEN | ty::DATETIME2N | ty::DATETIMEOFFSETN => {
                info.scale = self.byte().await?;
                let base = match info.scale {
                    0..=2 => 3,
                    3 | 4 => 4,
                    5..=7 => 5,
                    _ => return Err(Error::Protocol),
                };
                info.size = base
                    + match id {
                        ty::DATETIME2N => 3,
                        ty::DATETIMEOFFSETN => 5,
                        _ => 0,
                    };
                info.kind = Kind::ByteLength;
            }
            ty::GUID
            | ty::INTN
            | ty::DECIMAL
            | ty::NUMERIC
            | ty::BITN
            | ty::DECIMALN
            | ty::NUMERICN
            | ty::FLTN
            | ty::MONEYN
            | ty::DATETIMEN
            | ty::CHAR
            | ty::VARCHAR
            | ty::BINARY
            | ty::VARBINARY => {
                info.size = u32::from(self.byte().await?);
                if matches!(id, ty::DECIMAL | ty::NUMERIC | ty::DECIMALN | ty::NUMERICN) {
                    info.precision = self.byte().await?;
                    info.scale = self.byte().await?;
                }
                info.kind = Kind::ByteLength;
            }
            ty::XML => {
                let schema = self.byte().await?;
                if schema != 0 {
                    self.b_varchar().await?;
                    self.b_varchar().await?;
                    self.us_varchar().await?;
                }
                info.kind = Kind::Plp;
            }
            ty::UDT => {
                info.size = u32::from(self.u16().await?);
                self.b_varchar().await?;
                self.b_varchar().await?;
                info.udt = self.b_varchar().await?;
                self.us_varchar().await?;
                info.kind = Kind::Plp;
            }
            ty::BIGVARBIN | ty::BIGVARCHAR | ty::BIGBINARY | ty::BIGCHAR | ty::NVARCHAR | ty::NCHAR => {
                info.size = u32::from(self.u16().await?);
                if matches!(id, ty::BIGVARCHAR | ty::BIGCHAR | ty::NVARCHAR | ty::NCHAR) {
                    info.collation = Some(self.array().await?);
                }
                info.kind = if info.size == 0xFFFF { Kind::Plp } else { Kind::ShortLength };
            }
            ty::TEXT | ty::IMAGE | ty::NTEXT | ty::VARIANT => {
                info.size = self.u32().await?;
                if matches!(id, ty::TEXT | ty::NTEXT) {
                    info.collation = Some(self.array().await?);
                }
                if id == ty::VARIANT {
                    info.kind = Kind::Variant;
                } else {
                    let parts = self.byte().await?;
                    for _ in 0..parts {
                        self.us_varchar().await?;
                    }
                    info.kind = Kind::LongLength;
                }
            }
            _ => return Err(Error::Protocol),
        }
        Ok(info)
    }

    /// A value of the column's type, as go-mssqldb's readers consume it.
    async fn value(&mut self, info: &TypeInfo) -> Result<Value, Error> {
        let bytes = match info.kind {
            Kind::Fixed => {
                if info.id == ty::NULL {
                    return Ok(Value::Null);
                }
                self.take(info.size as usize).await?
            }
            Kind::ByteLength => {
                let length = usize::from(self.byte().await?);
                if length == 0 {
                    return Ok(Value::Null);
                }
                if length > info.size as usize {
                    return Err(Error::Protocol);
                }
                self.take(length).await?
            }
            Kind::ShortLength => {
                let length = self.u16().await?;
                if length == 0xFFFF {
                    return Ok(Value::Null);
                }
                self.take(usize::from(length)).await?
            }
            Kind::Plp => {
                let total = self.u64().await?;
                if total == u64::MAX {
                    return Ok(Value::Null);
                }
                if total != u64::MAX - 1 && total > MAX_PLP {
                    return Err(Error::Protocol);
                }
                let mut bytes = Vec::new();
                loop {
                    let chunk = self.u32().await?;
                    if chunk == 0 {
                        break;
                    }
                    bytes.extend(self.take(chunk as usize).await?);
                }
                bytes
            }
            Kind::LongLength => {
                let pointer = self.byte().await?;
                if pointer == 0 {
                    return Ok(Value::Null);
                }
                self.skip(usize::from(pointer) + 8).await?;
                let length = self.i32().await?;
                if length == -1 {
                    return Ok(Value::Null);
                }
                self.take(usize::try_from(length).map_err(|_| Error::Protocol)?).await?
            }
            Kind::Variant => {
                let length = self.i32().await?;
                if length == 0 {
                    return Ok(Value::Null);
                }
                let bytes = self.take(usize::try_from(length).map_err(|_| Error::Protocol)?).await?;
                return variant(&bytes);
            }
        };
        decode(info.id, info.scale, info.precision, info.collation, bytes)
    }
}

/// A value of a type from its bytes (go-mssqldb's `read*Type` decoders).
fn decode(id: u8, scale: u8, precision: u8, collation: Option<[u8; 5]>, bytes: Vec<u8>) -> Result<Value, Error> {
    let _ = precision;
    let le = |bytes: &[u8]| -> u64 { bytes.iter().rev().fold(0u64, |value, byte| (value << 8) | u64::from(*byte)) };
    Ok(match id {
        ty::INT1 | ty::INT2 | ty::INT4 | ty::INT8 | ty::INTN => match bytes.len() {
            1 => Value::Int(i64::from(bytes[0])),
            2 => Value::Int(i64::from(i16::from_le_bytes([bytes[0], bytes[1]]))),
            4 => Value::Int(i64::from(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))),
            8 => Value::Int(le(&bytes) as i64),
            _ => return Err(Error::Protocol),
        },
        ty::BIT | ty::BITN => match bytes.as_slice() {
            [bit] => Value::Bool(*bit != 0),
            _ => return Err(Error::Protocol),
        },
        ty::FLT4 | ty::FLT8 | ty::FLTN => match bytes.len() {
            4 => Value::Float(f64::from(f32::from_bits(le(&bytes) as u32))),
            8 => Value::Float(f64::from_bits(le(&bytes))),
            _ => return Err(Error::Protocol),
        },
        ty::MONEY | ty::MONEY4 | ty::MONEYN => match bytes.len() {
            // The high half first, then the low half.
            8 => Value::Bytes(scale_digits(&(((le(&bytes[..4]) << 32) | le(&bytes[4..])) as i64).to_string(), 4).into_bytes()),
            4 => Value::Bytes(scale_digits(&(le(&bytes) as u32 as i32).to_string(), 4).into_bytes()),
            _ => return Err(Error::Protocol),
        },
        ty::DATETIM4 | ty::DATETIME | ty::DATETIMEN => match bytes.len() {
            4 => {
                let days = le(&bytes[..2]) as i64;
                let minutes = le(&bytes[2..]) as i64;
                Value::Time(Time::new(days - DAYS_FROM_1900, minutes * 60, 0, 0))
            }
            8 => {
                let days = i64::from(le(&bytes[..4]) as u32 as i32);
                let ticks = le(&bytes[4..]);
                // `threeHundredthsOfASecondToNanos`: whole milliseconds, rounded.
                let millis = ((ticks % 300) as f64 / 0.3 + 0.5).trunc() as u32;
                Value::Time(Time::new(days - DAYS_FROM_1900, (ticks / 300) as i64, millis * 1_000_000, 0))
            }
            _ => return Err(Error::Protocol),
        },
        ty::DATEN => {
            if bytes.len() != 3 {
                return Err(Error::Protocol);
            }
            Value::Time(Time::new(le(&bytes) as i64 - DAYS_FROM_YEAR_ONE, 0, 0, 0))
        }
        ty::TIMEN => {
            let (seconds, nanos) = time_of_day(scale, &bytes);
            Value::Time(Time::new(-DAYS_FROM_YEAR_ONE, seconds, nanos, 0))
        }
        ty::DATETIME2N => {
            let split = bytes.len().checked_sub(3).ok_or(Error::Protocol)?;
            let (seconds, nanos) = time_of_day(scale, &bytes[..split]);
            Value::Time(Time::new(le(&bytes[split..]) as i64 - DAYS_FROM_YEAR_ONE, seconds, nanos, 0))
        }
        ty::DATETIMEOFFSETN => {
            let split = bytes.len().checked_sub(5).ok_or(Error::Protocol)?;
            let (seconds, nanos) = time_of_day(scale, &bytes[..split]);
            let days = le(&bytes[split..split + 3]) as i64;
            let offset = i64::from(i16::from_le_bytes([bytes[split + 3], bytes[split + 4]]));
            Value::Time(Time::new(days - DAYS_FROM_YEAR_ONE, seconds + offset * 60, nanos, (offset * 60) as i32))
        }
        ty::GUID => {
            let mut guid = bytes;
            guid.resize(16, 0);
            Value::Bytes(guid)
        }
        ty::DECIMAL | ty::NUMERIC | ty::DECIMALN | ty::NUMERICN => {
            let (sign, words) = bytes.split_first().ok_or(Error::Protocol)?;
            let mut magnitude = 0u128;
            for (index, word) in words.as_chunks::<4>().0.iter().enumerate().take(4) {
                magnitude |= u128::from(u32::from_le_bytes(*word)) << (32 * index);
            }
            let digits = if *sign == 0 && magnitude != 0 { format!("-{magnitude}") } else { magnitude.to_string() };
            Value::Bytes(scale_digits(&digits, scale).into_bytes())
        }
        ty::CHAR | ty::VARCHAR | ty::BIGVARCHAR | ty::BIGCHAR | ty::TEXT => chars(collation.unwrap_or_default(), bytes),
        ty::BINARY | ty::VARBINARY | ty::BIGVARBIN | ty::BIGBINARY | ty::IMAGE | ty::UDT => Value::Bytes(bytes),
        ty::NVARCHAR | ty::NCHAR | ty::NTEXT | ty::XML => Value::Text(nchar(&bytes)?),
        _ => return Err(Error::Protocol),
    })
}

/// `decodeTimeInt`: seconds and nanoseconds from a time in units of 10^-scale seconds.
fn time_of_day(scale: u8, bytes: &[u8]) -> (i64, u32) {
    let mut units = bytes.iter().rev().fold(0u64, |value, byte| (value << 8) | u64::from(*byte));
    for _ in 0..7u8.saturating_sub(scale) {
        units = units.wrapping_mul(10);
    }
    let nanos = units.wrapping_mul(100);
    ((nanos / 1_000_000_000) as i64, (nanos % 1_000_000_000) as u32)
}

/// `decimal.ScaleBytes`: integer digits with a point `scale` digits from the right, padded with zeros.
fn scale_digits(digits: &str, scale: u8) -> String {
    let (sign, digits) = match digits.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", digits),
    };
    let scale = usize::from(scale);
    let mut out = String::from(sign);
    if digits.len() <= scale {
        out.push('0');
    } else {
        out.push_str(&digits[..digits.len() - scale]);
    }
    if scale > 0 {
        out.push('.');
        for _ in digits.len()..scale {
            out.push('0');
        }
        out.push_str(&digits[digits.len().saturating_sub(scale)..]);
    }
    out
}

/// A SQL_VARIANT value (`readVariantTypeWithEncoding`): its base type, its properties, then the value.
fn variant(bytes: &[u8]) -> Result<Value, Error> {
    let [base, properties, rest @ ..] = bytes else {
        return Err(Error::Protocol);
    };
    let properties = usize::from(*properties);
    if rest.len() < properties {
        return Err(Error::Protocol);
    }
    let (props, data) = rest.split_at(properties);
    let data = data.to_vec();
    match *base {
        ty::TIMEN | ty::DATETIME2N | ty::DATETIMEOFFSETN => decode(*base, *props.first().ok_or(Error::Protocol)?, 0, None, data),
        ty::DECIMALN | ty::NUMERICN => {
            let [precision, scale, ..] = props else {
                return Err(Error::Protocol);
            };
            decode(*base, *scale, *precision, None, data)
        }
        ty::BIGVARCHAR | ty::BIGCHAR => {
            let collation: [u8; 5] = props.get(..5).ok_or(Error::Protocol)?.try_into().map_err(|_| Error::Protocol)?;
            decode(*base, 0, 0, Some(collation), data)
        }
        ty::GUID
        | ty::BIT
        | ty::INT1
        | ty::INT2
        | ty::INT4
        | ty::INT8
        | ty::DATETIME
        | ty::DATETIM4
        | ty::FLT4
        | ty::FLT8
        | ty::MONEY4
        | ty::MONEY
        | ty::DATEN => {
            // A fixed type read with a size of its own would leave the stream out of step.
            let size = match *base {
                ty::BIT | ty::INT1 => 1,
                ty::INT2 => 2,
                ty::DATEN => 3,
                ty::INT4 | ty::DATETIM4 | ty::FLT4 | ty::MONEY4 => 4,
                ty::GUID => 16,
                _ => 8,
            };
            if data.len() != size {
                return Err(Error::Protocol);
            }
            decode(*base, 0, 0, None, data)
        }
        ty::BIGVARBIN | ty::BIGBINARY | ty::NVARCHAR | ty::NCHAR => decode(*base, 0, 0, None, data),
        _ => Err(Error::Protocol),
    }
}

/// The code page tables of go-mssqldb (`internal/cp`), made by `scripts/tds-codepages.py`.
static CODE_PAGES: &[u8] = include_bytes!("tds_codepages.bin");

/// The code page of a collation (`collation2charset`), or `None` for the locales go-mssqldb passes through as bytes.
fn code_page(collation: [u8; 5]) -> Option<u16> {
    let sort = collation[4];
    let page = match sort {
        30..=34 => 437,
        40 | 41 | 42 | 44 | 49 | 55..=61 => 850,
        50..=54 | 71..=75 | 183..=186 | 210..=217 => 1252,
        80..=96 => 1250,
        104..=108 => 1251,
        112 | 113 | 114 | 121 | 124 => 1253,
        128..=130 => 1254,
        136..=138 => 1255,
        144..=146 => 1256,
        152..=160 => 1257,
        192 | 193 | 200 => 932,
        194 | 195 | 201 => 949,
        196 | 197 | 202 => 950,
        198 | 199 | 203 => 936,
        204..=206 => 874,
        _ => 0,
    };
    if page != 0 {
        return Some(page);
    }
    let lcid = u32::from_le_bytes([collation[0], collation[1], collation[2], collation[3]]) & 0x000F_FFFF;
    Some(match lcid {
        0x001e | 0x041e => 874,
        0x0411 | 0x10411 | 0x40411 => 932,
        0x0804 | 0x1004 | 0x20804 => 936,
        0x0012 | 0x0412 => 949,
        0x0404 | 0x1404 | 0x0c04 | 0x7c04 | 0x30404 | 0x21404 => 950,
        0x041c | 0x041a | 0x0405 | 0x040e | 0x104e | 0x0415 | 0x0418 | 0x041b | 0x0424 | 0x1040e | 0x0442 | 0x081A | 0x141A => 1250,
        0x0423 | 0x0402 | 0x042f | 0x0419 | 0x0c1a | 0x0422 | 0x043f | 0x0444 | 0x082c | 0x046D | 0x0485 | 0x201A => 1251,
        0x0408 => 1253,
        0x041f | 0x042c | 0x0443 => 1254,
        0x040d => 1255,
        0x0401 | 0x0801 | 0xc01 | 0x1001 | 0x1401 | 0x1801 | 0x1c01 | 0x2001 | 0x2401 | 0x2801 | 0x2c01 | 0x3001 | 0x3401 | 0x3801 | 0x3c01 | 0x4001
        | 0x0429 | 0x0420 | 0x0480 | 0x048C => 1256,
        0x0425 | 0x0426 | 0x0427 | 0x0827 => 1257,
        0x042a => 1258,
        0x0439 | 0x045a | 0x0465 | 0x043A | 0x0445 | 0x044D | 0x0451 | 0x0453 | 0x0454 | 0x0461 | 0x0463 | 0x0481 => return None,
        _ => 1252,
    })
}

/// A code page's single-byte runes and its double-byte pairs, from [`CODE_PAGES`].
fn page_tables(number: u16) -> Option<(&'static [u8], &'static [u8])> {
    let data = CODE_PAGES;
    let count = usize::from(u16::from_le_bytes([data[6], data[7]]));
    let mut offset = 8;
    for _ in 0..count {
        let page = u16::from_le_bytes([data[offset], data[offset + 1]]);
        let single = &data[offset + 2..offset + 2 + 1024];
        let pairs = u32::from_le_bytes(data[offset + 1026..offset + 1030].try_into().ok()?) as usize;
        let double = &data[offset + 1030..offset + 1030 + pairs * 6];
        if page == number {
            return Some((single, double));
        }
        offset += 1030 + pairs * 6;
    }
    None
}

/// Single-byte text as go-mssqldb decodes it (`CharsetToUTF8`).
fn chars(collation: [u8; 5], bytes: Vec<u8>) -> Value {
    let Some(page) = code_page(collation) else {
        return match String::from_utf8(bytes) {
            Ok(text) => Value::Text(text),
            Err(error) => Value::Chars(error.into_bytes()),
        };
    };
    if bytes.is_ascii() {
        return Value::Text(String::from_utf8(bytes).unwrap_or_default());
    }
    let Some((single, double)) = page_tables(page) else {
        return Value::Chars(bytes);
    };
    let rune_of = |byte: u8| i32::from_le_bytes(single[usize::from(byte) * 4..usize::from(byte) * 4 + 4].try_into().unwrap_or([0; 4]));
    let pair = |code: u16| -> Option<u32> {
        let (mut low, mut high) = (0, double.len() / 6);
        while low < high {
            let middle = (low + high) / 2;
            let entry = &double[middle * 6..middle * 6 + 6];
            let key = u16::from_le_bytes([entry[0], entry[1]]);
            match key.cmp(&code) {
                std::cmp::Ordering::Equal => return Some(u32::from_le_bytes([entry[2], entry[3], entry[4], entry[5]])),
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
            }
        }
        None
    };
    let mut text = String::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let mut rune = rune_of(bytes[index]) as u32;
        if rune_of(bytes[index]) == -1 {
            if index + 1 == bytes.len() {
                rune = 0xFFFD;
            } else {
                let code = u16::from(bytes[index + 1]) | (u16::from(bytes[index]) << 8);
                index += 1;
                rune = pair(code).unwrap_or(0xFFFD);
            }
        }
        text.push(char::from_u32(rune).unwrap_or('\u{FFFD}'));
        index += 1;
    }
    Value::Text(text)
}

/// NCHAR text: UTF-16LE of an even length, unpaired surrogates replaced (`decodeUcs2`).
fn nchar(bytes: &[u8]) -> Result<String, Error> {
    if !bytes.len().is_multiple_of(2) {
        return Err(Error::Protocol);
    }
    Ok(ucs2(bytes))
}

fn ucs2(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    String::from_utf16_lossy(&units)
}

pub(crate) fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn b_varchar_at(bytes: &[u8]) -> Option<(String, &[u8])> {
    let length = usize::from(*bytes.first()?) * 2;
    let text = bytes.get(1..1 + length)?;
    Some((ucs2(text), &bytes[1 + length..]))
}

/// PRELOGIN (`writePrelogin`, `readPrelogin`, `interpretPreloginResponse`): asks for encryption and requires the
/// server to agree.
async fn prelogin(tcp: &mut TcpStream) -> Result<(), Error> {
    let version = CLIENT_VERSION.to_le_bytes();
    let fields: [(u8, &[u8]); 5] = [(0, &[version[0], version[1], version[2], version[3], 0, 0]), (1, &[1]), (2, &[0]), (3, &[0, 0, 0, 0]), (4, &[0])];
    let mut body = Vec::new();
    let mut offset = (5 * fields.len() + 1) as u16;
    for (token, value) in &fields {
        body.push(*token);
        body.extend_from_slice(&offset.to_be_bytes());
        body.extend_from_slice(&(value.len() as u16).to_be_bytes());
        offset += value.len() as u16;
    }
    body.push(0xFF);
    for (_, value) in &fields {
        body.extend_from_slice(value);
    }
    let mut packet = header(PRELOGIN, true, body.len(), 1).to_vec();
    packet.extend(body);
    tcp.write_all(&packet).await?;
    // The reply: packets until the last one, which must be a reply.
    let mut reply = Vec::new();
    let mut kind;
    loop {
        let mut header = [0u8; HEADER];
        tcp.read_exact(&mut header).await?;
        kind = header[0];
        let size = usize::from(u16::from_be_bytes([header[2], header[3]]));
        if !(HEADER..=DEFAULT_PACKET_SIZE).contains(&size) {
            return Err(Error::Protocol);
        }
        let start = reply.len();
        reply.resize(start + size - HEADER, 0);
        tcp.read_exact(&mut reply[start..]).await?;
        if header[1] != 0 {
            break;
        }
    }
    if kind != REPLY || reply.is_empty() {
        return Err(Error::Protocol);
    }
    let mut encryption = None;
    let mut offset = 0;
    loop {
        let token = *reply.get(offset).ok_or(Error::Protocol)?;
        if token == 0xFF {
            break;
        }
        let option = reply.get(offset..offset + 5).ok_or(Error::Protocol)?;
        let start = usize::from(u16::from_be_bytes([option[1], option[2]]));
        let length = usize::from(u16::from_be_bytes([option[3], option[4]]));
        // TRACEID data is not read; every other option must lie inside the reply.
        if token != 5 {
            let value = reply.get(start..start + length).ok_or(Error::Protocol)?;
            match token {
                1 => encryption = value.first().copied(),
                6 if length != 1 => return Err(Error::Protocol),
                _ => {}
            }
        }
        offset += 5;
    }
    match encryption {
        None => Err(Error::Protocol),
        // Off or not supported: the server would not encrypt everything.
        Some(0 | 2) => Err(Error::Tls),
        Some(_) => Ok(()),
    }
}

/// LOGIN7 (`sendLogin`) for SQL authentication.
fn login7(settings: &Settings<'_>, packet_size: usize) -> Vec<u8> {
    let host = utf16(WORKSTATION);
    let user = utf16(settings.user);
    let password: Vec<u8> = utf16(settings.password).into_iter().map(|byte| (byte.rotate_left(4)) ^ 0xA5).collect();
    let application = utf16(APPLICATION);
    let server = utf16(settings.host);
    let interface = utf16(INTERFACE);
    let database = utf16(settings.database);
    let fields: [&[u8]; 7] = [&host, &user, &password, &application, &server, &interface, &database];
    let characters = |bytes: &[u8]| (bytes.len() / 2) as u16;
    const FIXED: usize = 94;
    let mut variable = Vec::new();
    let mut offsets = Vec::new();
    let mut offset = FIXED as u16;
    // HostName, UserName, Password, AppName, ServerName, then CtlIntName, Language (empty) and Database.
    for (index, field) in fields.iter().enumerate() {
        if index == 6 {
            offsets.push((offset, 0)); // Language
        }
        offsets.push((offset, characters(field)));
        offset += field.len() as u16;
        variable.extend_from_slice(field);
        if index == 4 {
            offsets.push((0, 0)); // Extension: none
        }
    }
    let total = (FIXED + variable.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&TDS74.to_le_bytes());
    out.extend_from_slice(&(packet_size as u32).to_le_bytes());
    out.extend_from_slice(&CLIENT_VERSION.to_le_bytes());
    out.extend_from_slice(&std::process::id().to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // ConnectionID
    out.push(0x20 | 0x80); // OptionFlags1: fUseDB | fSetLang
    out.push(0x02); // OptionFlags2: fODBC
    out.push(0); // TypeFlags
    out.push(0); // OptionFlags3
    out.extend_from_slice(&0i32.to_le_bytes()); // ClientTimeZone
    out.extend_from_slice(&0u32.to_le_bytes()); // ClientLCID
    // HostName, UserName, Password, AppName, ServerName, Extension, CtlIntName, Language, Database.
    for (start, length) in &offsets {
        out.extend_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
    }
    out.extend_from_slice(&[0; 6]); // ClientID
    let end = offset.to_le_bytes();
    for _ in 0..3 {
        // SSPI, AtchDBFile, ChangePassword: empty, at the end of the data.
        out.extend_from_slice(&end);
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    out.extend_from_slice(&0u32.to_le_bytes()); // SSPILongLength
    debug_assert_eq!(out.len(), FIXED);
    out.extend(variable);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_are_obfuscated_as_go_mssqldb_does() {
        // `manglePassword("a")`: 'a' is 0x61 0x00 in UTF-16LE.
        let mangled: Vec<u8> = utf16("a").into_iter().map(|byte| byte.rotate_left(4) ^ 0xA5).collect();
        assert_eq!(mangled, [0x61u8.rotate_right(4) ^ 0xA5, 0xA5]);
    }

    #[test]
    fn variants_decode_their_base_types() {
        assert_eq!(variant(&[ty::INT4, 0, 7, 0, 0, 0]).unwrap(), Value::Int(7));
        let text = [&[ty::NVARCHAR, 7, 9, 4, 208, 0, 52, 8, 0][..], &utf16("ab")].concat();
        assert_eq!(variant(&text).unwrap(), Value::Text("ab".into()));
        assert!(variant(&[ty::INT4, 0, 7]).is_err());
    }

    #[test]
    fn handshake_names_follow_go() {
        let handshake = Handshake { version: rustls::ProtocolVersion::TLSv1_3, cipher: rustls::CipherSuite::TLS13_AES_128_GCM_SHA256 };
        assert_eq!(handshake.version_name(), "TLS 1.3");
        assert_eq!(handshake.cipher_name(), "TLS_AES_128_GCM_SHA256");
        let handshake = Handshake { version: rustls::ProtocolVersion::TLSv1_2, cipher: rustls::CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256 };
        assert_eq!(handshake.version_name(), "TLS 1.2");
        assert_eq!(handshake.cipher_name(), "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256");
    }
}
