//! A small, strict RESP2/RESP3 client for Redis over verified TLS: one connection per operation.
//!
//! Commands always go out as RESP arrays of bulk strings, never as inline commands, so no argument can be read as
//! more than one argument or as another command, whatever bytes it holds. Replies are read by an iterative parser
//! (no recursion, so nesting cannot grow the stack) under fixed limits: the length of one bulk string, the bytes and
//! the number of values in one reply, and the nesting depth. Every read and write runs under the operation's
//! deadline. A push message (`>`) where a reply is due is refused: the driver never subscribes or tracks keys, so one
//! could only come from a server that is not answering the command sent. Attributes (`|`) are read and dropped, as
//! RESP3 asks of clients that do not use them.

use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;

/// How long the TCP connection may take, as the other engines' connect timeout.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// The longest header line (type byte, length or simple value, CRLF). Simple strings and errors are short; numbers
/// shorter still.
const MAX_LINE: usize = 64 * 1024;
/// How many bytes one read asks for.
const READ_BYTES: usize = 16 * 1024;

/// The limits one reply is read under.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// The longest single bulk string, verbatim string or bulk error.
    pub(crate) bulk: usize,
    /// The most bytes one whole reply may take on the wire.
    pub(crate) reply: usize,
    /// The most values (scalars and aggregates) one reply may hold.
    pub(crate) values: usize,
    /// The deepest nesting of aggregates.
    pub(crate) depth: usize,
}

/// The limits of every reply the driver reads: 64 MiB for one value, 128 MiB and about a million values for a reply,
/// and 16 levels. Redis's own replies nest at most a few levels (XINFO STREAM FULL is the deepest the allowlist has).
pub(crate) const LIMITS: Limits = Limits { bulk: 64 << 20, reply: 128 << 20, values: 1 << 20, depth: 16 };

/// Why an exchange failed. Only the kind is kept: no server text reaches a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RespError {
    /// The TCP connection could not be made, or broke.
    Connection,
    /// The TLS handshake failed: the certificate, its name or the protocol.
    Tls,
    /// The deadline passed.
    Timeout,
    /// The peer answered, but not in RESP.
    Malformed,
    /// A value or a reply was larger than the limits allow.
    TooLarge,
}

/// One RESP value. Text values keep their bytes: Redis strings are binary safe.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Frame {
    Simple(Vec<u8>),
    /// An error reply, simple (`-`) or bulk (`!`).
    Error(Vec<u8>),
    Integer(i64),
    Bulk(Vec<u8>),
    /// RESP3 null, or a RESP2 null bulk string or array.
    Null,
    Boolean(bool),
    /// A RESP3 double as the server wrote it (`1.5`, `inf`, `-inf`, `nan`): its exact text, never rounded through f64.
    Double(String),
    /// A RESP3 big number's digits.
    BigNumber(String),
    /// A verbatim string's text, without its three-letter format.
    Verbatim(Vec<u8>),
    Array(Vec<Frame>),
    Set(Vec<Frame>),
    Map(Vec<(Frame, Frame)>),
    Push(Vec<Frame>),
}

impl Frame {
    /// The bytes of a string value: bulk, simple or verbatim.
    pub(crate) fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bulk(bytes) | Self::Simple(bytes) | Self::Verbatim(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// A string value as UTF-8 text.
    pub(crate) fn text(&self) -> Option<&str> {
        self.bytes().and_then(|bytes| std::str::from_utf8(bytes).ok())
    }

    /// The items of an array or set (RESP2 sends sets as arrays).
    pub(crate) fn items(&self) -> Option<&[Frame]> {
        match self {
            Self::Array(items) | Self::Set(items) => Some(items),
            _ => None,
        }
    }

    /// The pairs of a map. RESP2 sends maps as flat arrays of keys and values; the driver always speaks RESP3, so
    /// only a real map is one.
    pub(crate) fn pairs(&self) -> Option<&[(Frame, Frame)]> {
        match self {
            Self::Map(pairs) => Some(pairs),
            _ => None,
        }
    }
}

/// An aggregate being read: what it is, how many values it still needs, and the values so far.
struct Pending {
    kind: Aggregate,
    left: usize,
    items: Vec<Frame>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Aggregate {
    Array,
    Set,
    Push,
    /// A map, read as a flat list of keys and values.
    Map,
    /// An attribute: a map that precedes a value and is dropped.
    Attribute,
}

impl Pending {
    fn finish(self) -> Frame {
        match self.kind {
            Aggregate::Array => Frame::Array(self.items),
            Aggregate::Set => Frame::Set(self.items),
            Aggregate::Push => Frame::Push(self.items),
            Aggregate::Map | Aggregate::Attribute => {
                let mut pairs = Vec::with_capacity(self.items.len() / 2);
                let mut items = self.items.into_iter();
                while let (Some(key), Some(value)) = (items.next(), items.next()) {
                    pairs.push((key, value));
                }
                Frame::Map(pairs)
            }
        }
    }
}

/// Reads RESP values from a stream, with the bytes read but not yet parsed.
pub(crate) struct Reader<S> {
    stream: S,
    deadline: Instant,
    buffer: Vec<u8>,
    start: usize,
}

impl<S: AsyncRead + Unpin> Reader<S> {
    pub(crate) fn new(stream: S, deadline: Instant) -> Self {
        Self { stream, deadline, buffer: Vec::new(), start: 0 }
    }

    /// Read more bytes; a connection that ends here ends in the middle of a reply.
    async fn fill(&mut self) -> Result<(), RespError> {
        if self.start > 0 && self.start == self.buffer.len() {
            self.buffer.clear();
            self.start = 0;
        } else if self.start > READ_BYTES * 4 {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
        let mut chunk = [0u8; READ_BYTES];
        let read = tokio::time::timeout_at(self.deadline, self.stream.read(&mut chunk)).await.map_err(|_| RespError::Timeout)?;
        let read = read.map_err(|_| RespError::Connection)?;
        if read == 0 {
            return Err(RespError::Connection);
        }
        self.buffer.extend_from_slice(&chunk[..read]);
        Ok(())
    }

    /// One line without its CRLF. A bare LF or CR inside it is not RESP.
    async fn line(&mut self, budget: &mut usize) -> Result<Vec<u8>, RespError> {
        // Bytes after `start` already searched; relative, since a fill may move the unread bytes to the front.
        let mut searched = 0;
        loop {
            if let Some(offset) = self.buffer[self.start + searched..].iter().position(|&byte| byte == b'\n') {
                let end = self.start + searched + offset;
                if end == self.start || self.buffer[end - 1] != b'\r' {
                    return Err(RespError::Malformed);
                }
                let line = self.buffer[self.start..end - 1].to_vec();
                if line.contains(&b'\r') {
                    return Err(RespError::Malformed);
                }
                self.consume(end + 1 - self.start, budget)?;
                return Ok(line);
            }
            if self.buffer.len() - self.start > MAX_LINE {
                return Err(RespError::TooLarge);
            }
            searched = self.buffer.len() - self.start;
            self.fill().await?;
        }
    }

    /// Exactly `length` bytes followed by CRLF.
    async fn exact(&mut self, length: usize, budget: &mut usize) -> Result<Vec<u8>, RespError> {
        // Count the bytes against the reply before reading them, so a huge length never makes the driver wait for or
        // buffer them.
        if length.saturating_add(2) > *budget {
            return Err(RespError::TooLarge);
        }
        while self.buffer.len() - self.start < length + 2 {
            self.fill().await?;
        }
        let end = self.start + length;
        if &self.buffer[end..end + 2] != b"\r\n" {
            return Err(RespError::Malformed);
        }
        let bytes = self.buffer[self.start..end].to_vec();
        self.consume(length + 2, budget)?;
        Ok(bytes)
    }

    fn consume(&mut self, count: usize, budget: &mut usize) -> Result<(), RespError> {
        *budget = budget.checked_sub(count).ok_or(RespError::TooLarge)?;
        self.start += count;
        Ok(())
    }

    /// Read one whole reply.
    pub(crate) async fn frame(&mut self, limits: Limits) -> Result<Frame, RespError> {
        let mut budget = limits.reply;
        let mut values = 0usize;
        let mut stack: Vec<Pending> = Vec::new();
        loop {
            let line = self.line(&mut budget).await?;
            let (&kind, rest) = line.split_first().ok_or(RespError::Malformed)?;
            values += 1;
            if values > limits.values {
                return Err(RespError::TooLarge);
            }
            let mut value = match kind {
                b'+' => Some(Frame::Simple(rest.to_vec())),
                b'-' => Some(Frame::Error(rest.to_vec())),
                b':' => Some(Frame::Integer(integer(rest)?)),
                b'_' if rest.is_empty() => Some(Frame::Null),
                b'#' => Some(Frame::Boolean(match rest {
                    b"t" => true,
                    b"f" => false,
                    _ => return Err(RespError::Malformed),
                })),
                b',' => Some(Frame::Double(double(rest)?)),
                b'(' => Some(Frame::BigNumber(big_number(rest)?)),
                b'$' | b'!' | b'=' => match length(rest, kind == b'$')? {
                    None => Some(Frame::Null),
                    Some(size) if size > limits.bulk => return Err(RespError::TooLarge),
                    Some(size) => {
                        let bytes = self.exact(size, &mut budget).await?;
                        Some(match kind {
                            b'$' => Frame::Bulk(bytes),
                            b'!' => Frame::Error(bytes),
                            // `=15\r\ntxt:Some string\r\n`: a three-letter format, a colon, then the text.
                            _ if bytes.len() >= 4 && bytes[3] == b':' => Frame::Verbatim(bytes[4..].to_vec()),
                            _ => return Err(RespError::Malformed),
                        })
                    }
                },
                b'*' | b'~' | b'>' | b'%' | b'|' => {
                    // Only an array may be a RESP2 null (`*-1`).
                    match length(rest, kind == b'*')? {
                        None => Some(Frame::Null),
                        Some(count) => {
                            let (aggregate, left) = match kind {
                                b'*' => (Aggregate::Array, Some(count)),
                                b'~' => (Aggregate::Set, Some(count)),
                                b'>' => (Aggregate::Push, Some(count)),
                                b'%' => (Aggregate::Map, count.checked_mul(2)),
                                _ => (Aggregate::Attribute, count.checked_mul(2)),
                            };
                            let left = left.ok_or(RespError::TooLarge)?;
                            // A count can never exceed the values still allowed, so it cannot reserve memory the
                            // reply will not fill.
                            if left > limits.values - values {
                                return Err(RespError::TooLarge);
                            }
                            if stack.len() >= limits.depth {
                                return Err(RespError::TooLarge);
                            }
                            if aggregate == Aggregate::Push && stack.is_empty() {
                                // An out-of-band message where a reply is due.
                                return Err(RespError::Malformed);
                            }
                            let pending = Pending { kind: aggregate, left, items: Vec::with_capacity(left.min(1024)) };
                            if left == 0 {
                                if aggregate == Aggregate::Attribute { None } else { Some(pending.finish()) }
                            } else {
                                stack.push(pending);
                                None
                            }
                        }
                    }
                }
                _ => return Err(RespError::Malformed),
            };
            // Hand finished values up the stack until one is still waiting for more.
            while let Some(done) = value.take() {
                let Some(top) = stack.last_mut() else { return Ok(done) };
                top.items.push(done);
                top.left -= 1;
                if top.left == 0 {
                    let finished = stack.pop().unwrap_or_else(|| unreachable!("the top was just read"));
                    if finished.kind != Aggregate::Attribute {
                        value = Some(finished.finish());
                    }
                }
            }
        }
    }
}

/// A RESP integer: an optional sign and decimal digits, within i64.
fn integer(text: &[u8]) -> Result<i64, RespError> {
    let digits = text.strip_prefix(b"-").or_else(|| text.strip_prefix(b"+")).unwrap_or(text);
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return Err(RespError::Malformed);
    }
    std::str::from_utf8(text).ok().and_then(|text| text.strip_prefix('+').unwrap_or(text).parse().ok()).ok_or(RespError::Malformed)
}

/// The length of a bulk string or aggregate: digits, or `-1` for a RESP2 null where `nullable`.
fn length(text: &[u8], nullable: bool) -> Result<Option<usize>, RespError> {
    if nullable && text == b"-1" {
        return Ok(None);
    }
    if text.is_empty() || text.len() > 19 || !text.iter().all(u8::is_ascii_digit) {
        return Err(RespError::Malformed);
    }
    std::str::from_utf8(text).ok().and_then(|text| text.parse::<usize>().ok()).map(Some).ok_or(RespError::Malformed)
}

/// A RESP3 double's text: `inf`, `-inf`, `nan`, or a decimal number with an optional exponent.
fn double(text: &[u8]) -> Result<String, RespError> {
    let text = std::str::from_utf8(text).map_err(|_| RespError::Malformed)?;
    if matches!(text, "inf" | "-inf" | "nan") {
        return Ok(text.to_owned());
    }
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(index) => (&text[..index], Some(&text[index + 1..])),
        None => (text, None),
    };
    let mantissa = mantissa.strip_prefix(['-', '+']).unwrap_or(mantissa);
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    let exponent_valid = exponent.is_none_or(|exponent| {
        let exponent = exponent.strip_prefix(['-', '+']).unwrap_or(exponent);
        !exponent.is_empty() && digits(exponent)
    });
    if (whole.is_empty() && fraction.is_empty()) || !digits(whole) || !digits(fraction) || !exponent_valid || text.len() > 64 {
        return Err(RespError::Malformed);
    }
    Ok(text.to_owned())
}

/// A RESP3 big number: an optional minus and decimal digits.
fn big_number(text: &[u8]) -> Result<String, RespError> {
    let digits = text.strip_prefix(b"-").unwrap_or(text);
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) || text.len() > 4096 {
        return Err(RespError::Malformed);
    }
    Ok(String::from_utf8_lossy(text).into_owned())
}

/// A command as RESP: an array of bulk strings.
pub(crate) fn encode(arguments: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + arguments.iter().map(|argument| argument.len() + 16).sum::<usize>());
    out.extend_from_slice(format!("*{}\r\n", arguments.len()).as_bytes());
    for argument in arguments {
        out.extend_from_slice(format!("${}\r\n", argument.len()).as_bytes());
        out.extend_from_slice(argument);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// The TLS stream of a connection.
pub(crate) type TlsStream = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

/// A connection to Redis: commands are written whole, replies read one at a time in order.
pub(crate) struct Connection<S> {
    reader: Reader<S>,
}

impl Connection<TlsStream> {
    /// Connect over verified TLS. Nothing is sent yet.
    pub(crate) async fn open(
        host: &str,
        port: u16,
        config: Arc<rustls::ClientConfig>,
        name: rustls::pki_types::ServerName<'static>,
        deadline: Instant,
    ) -> Result<Self, RespError> {
        let connect_deadline = deadline.min(Instant::now() + CONNECT_TIMEOUT);
        let tcp = tokio::time::timeout_at(connect_deadline, tokio::net::TcpStream::connect((host, port)))
            .await
            .map_err(|_| RespError::Timeout)?
            .map_err(|_| RespError::Connection)?;
        let _ = tcp.set_nodelay(true);
        let connector = tokio_rustls::TlsConnector::from(config);
        let tls = tokio::time::timeout_at(deadline, connector.connect(name, tcp)).await.map_err(|_| RespError::Timeout)?.map_err(|error| {
            // A failure of TLS itself carries the rustls error; anything else is the network under it.
            if error.get_ref().is_some_and(|inner| inner.is::<rustls::Error>()) { RespError::Tls } else { RespError::Connection }
        })?;
        Ok(Self { reader: Reader::new(tls, deadline) })
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    #[cfg(test)]
    pub(crate) fn over(stream: S, deadline: Instant) -> Self {
        Self { reader: Reader::new(stream, deadline) }
    }

    async fn write(&mut self, bytes: &[u8]) -> Result<(), RespError> {
        let deadline = self.reader.deadline;
        let stream = &mut self.reader.stream;
        tokio::time::timeout_at(deadline, async {
            stream.write_all(bytes).await?;
            stream.flush().await
        })
        .await
        .map_err(|_| RespError::Timeout)?
        .map_err(|_| RespError::Connection)
    }

    /// Send one command and read its reply.
    pub(crate) async fn command(&mut self, arguments: &[&[u8]]) -> Result<Frame, RespError> {
        self.write(&encode(arguments)).await?;
        self.reader.frame(LIMITS).await
    }

    /// Send several commands at once and read their replies in order: one round trip instead of one per command.
    pub(crate) async fn pipeline(&mut self, commands: &[Vec<&[u8]>]) -> Result<Vec<Frame>, RespError> {
        let mut out = Vec::new();
        for command in commands {
            out.extend_from_slice(&encode(command));
        }
        self.write(&out).await?;
        let mut replies = Vec::with_capacity(commands.len());
        for _ in commands {
            replies.push(self.reader.frame(LIMITS).await?);
        }
        Ok(replies)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    /// A stream that hands out its bytes `step` at a time, so every value straddles reads.
    struct Trickle {
        bytes: Vec<u8>,
        at: usize,
        step: usize,
    }

    impl AsyncRead for Trickle {
        fn poll_read(mut self: Pin<&mut Self>, _: &mut Context<'_>, buffer: &mut tokio::io::ReadBuf<'_>) -> Poll<std::io::Result<()>> {
            let end = (self.at + self.step).min(self.bytes.len()).min(self.at + buffer.remaining());
            let at = self.at;
            buffer.put_slice(&self.bytes[at..end]);
            self.at = end;
            Poll::Ready(Ok(()))
        }
    }

    fn deadline() -> Instant {
        Instant::now() + std::time::Duration::from_secs(5)
    }

    async fn parse_with(bytes: &[u8], step: usize, limits: Limits) -> Result<Frame, RespError> {
        Reader::new(Trickle { bytes: bytes.to_vec(), at: 0, step }, deadline()).frame(limits).await
    }

    async fn parse(bytes: &[u8]) -> Result<Frame, RespError> {
        let whole = parse_with(bytes, bytes.len().max(1), LIMITS).await;
        // Read a byte at a time, every value and line is cut across reads: the result must not change.
        assert_eq!(parse_with(bytes, 1, LIMITS).await, whole, "{:?}", String::from_utf8_lossy(bytes));
        whole
    }

    fn bulk(text: &str) -> Frame {
        Frame::Bulk(text.as_bytes().to_vec())
    }

    #[tokio::test]
    async fn every_type_parses() {
        assert_eq!(parse(b"+OK\r\n").await, Ok(Frame::Simple(b"OK".to_vec())));
        assert_eq!(parse(b"-WRONGPASS invalid\r\n").await, Ok(Frame::Error(b"WRONGPASS invalid".to_vec())));
        assert_eq!(parse(b"!21\r\nSYNTAX invalid syntax\r\n").await, Ok(Frame::Error(b"SYNTAX invalid syntax".to_vec())));
        assert_eq!(parse(b":-9223372036854775808\r\n").await, Ok(Frame::Integer(i64::MIN)));
        assert_eq!(parse(b":+7\r\n").await, Ok(Frame::Integer(7)));
        assert_eq!(parse(b"$5\r\nhe\r\no\r\n").await, Ok(bulk("he\r\no")));
        assert_eq!(parse(b"$0\r\n\r\n").await, Ok(bulk("")));
        assert_eq!(parse(b"$3\r\n\xff\x00\x01\r\n").await, Ok(Frame::Bulk(vec![0xff, 0, 1])));
        assert_eq!(parse(b"$-1\r\n").await, Ok(Frame::Null));
        assert_eq!(parse(b"*-1\r\n").await, Ok(Frame::Null));
        assert_eq!(parse(b"_\r\n").await, Ok(Frame::Null));
        assert_eq!(parse(b"#t\r\n").await, Ok(Frame::Boolean(true)));
        assert_eq!(parse(b"#f\r\n").await, Ok(Frame::Boolean(false)));
        for double in ["1.5", "-0.10000000000000001", "inf", "-inf", "nan", "3", "1e-7", "2.5E+10"] {
            assert_eq!(parse(format!(",{double}\r\n").as_bytes()).await, Ok(Frame::Double(double.into())), "{double}");
        }
        assert_eq!(
            parse(b"(-3492890328409238509324850943850943825024385\r\n").await,
            Ok(Frame::BigNumber("-3492890328409238509324850943850943825024385".into()))
        );
        assert_eq!(parse(b"=15\r\ntxt:Some string\r\n").await, Ok(Frame::Verbatim(b"Some string".to_vec())));
        assert_eq!(parse(b"*0\r\n").await, Ok(Frame::Array(Vec::new())));
        assert_eq!(parse(b"*2\r\n$1\r\na\r\n:1\r\n").await, Ok(Frame::Array(vec![bulk("a"), Frame::Integer(1)])));
        assert_eq!(parse(b"~2\r\n+a\r\n+b\r\n").await, Ok(Frame::Set(vec![Frame::Simple(b"a".to_vec()), Frame::Simple(b"b".to_vec())])));
        assert_eq!(
            parse(b"%2\r\n+first\r\n:1\r\n+second\r\n*1\r\n,2.5\r\n").await,
            Ok(Frame::Map(vec![
                (Frame::Simple(b"first".to_vec()), Frame::Integer(1)),
                (Frame::Simple(b"second".to_vec()), Frame::Array(vec![Frame::Double("2.5".into())]))
            ]))
        );
        assert_eq!(parse(b"%0\r\n").await, Ok(Frame::Map(Vec::new())));
        // Nested aggregates end together.
        assert_eq!(parse(b"*1\r\n*1\r\n*1\r\n*0\r\n").await, Ok(Frame::Array(vec![Frame::Array(vec![Frame::Array(vec![Frame::Array(vec![])])])])));
    }

    #[tokio::test]
    async fn attributes_are_dropped_and_pushes_refused() {
        // An attribute before the reply, and one before a value inside an aggregate.
        assert_eq!(
            parse(b"|1\r\n+key-popularity\r\n%0\r\n*2\r\n:1\r\n|1\r\n+a\r\n+b\r\n:2\r\n").await,
            Ok(Frame::Array(vec![Frame::Integer(1), Frame::Integer(2)]))
        );
        assert_eq!(parse(b"|0\r\n:5\r\n").await, Ok(Frame::Integer(5)));
        // An out-of-band push where a reply is due.
        assert_eq!(parse(b">2\r\n+message\r\n+x\r\n").await, Err(RespError::Malformed));
        // A push inside a reply is a value like an array (no server sends one, but it is well formed).
        assert_eq!(parse(b"*1\r\n>1\r\n:1\r\n").await, Ok(Frame::Array(vec![Frame::Push(vec![Frame::Integer(1)])])));
    }

    #[tokio::test]
    async fn malformed_replies_are_refused() {
        for bytes in [
            &b"OK\r\n"[..],
            b"HTTP/1.1 400 Bad Request\r\n",
            b"\r\n",
            b"+OK\n",
            b"+O\rK\r\n",
            b":\r\n",
            b":1.5\r\n",
            b":-\r\n",
            b":99999999999999999999\r\n",
            b"$-2\r\n",
            b"$+1\r\nx\r\n",
            b"$ 1\r\nx\r\n",
            b"$1\r\nxy\r\n",
            b"$2\r\nx\r\n\r\n",
            b"*-1x\r\n",
            b"~-1\r\n",
            b"%-1\r\n",
            b"#x\r\n",
            b"_x\r\n",
            b",1.2.3\r\n",
            b",\r\n",
            b",.\r\n",
            b",1e\r\n",
            b",infinity\r\n",
            b"(12a\r\n",
            b"(\r\n",
            b"=3\r\ntxt\r\n",
            b"=5\r\ntxt-a\r\n",
            b"?1\r\n",
        ] {
            assert_eq!(parse(bytes).await, Err(RespError::Malformed), "{:?}", String::from_utf8_lossy(bytes));
        }
    }

    #[tokio::test]
    async fn partial_replies_are_broken_connections() {
        for bytes in [&b""[..], b"+OK", b"+OK\r", b"$5\r\nhel", b"*2\r\n:1\r\n", b"%1\r\n+a\r\n", b"|1\r\n+a\r\n+b\r\n"] {
            assert_eq!(parse(bytes).await, Err(RespError::Connection), "{:?}", String::from_utf8_lossy(bytes));
        }
    }

    #[tokio::test]
    async fn oversized_and_deep_replies_are_refused() {
        let small = Limits { bulk: 4, reply: 64, values: 8, depth: 3 };
        assert_eq!(parse_with(b"$4\r\nabcd\r\n", 3, small).await, Ok(bulk("abcd")));
        // One bulk string over its limit, without waiting for its bytes.
        assert_eq!(parse_with(b"$5\r\n", 1, small).await, Err(RespError::TooLarge));
        assert_eq!(parse_with(b"!5\r\n", 1, small).await, Err(RespError::TooLarge));
        assert_eq!(parse_with(b"$9223372036854775807\r\n", 1, LIMITS).await, Err(RespError::TooLarge));
        // An aggregate claiming more values than the reply may hold, refused before it is read.
        assert_eq!(parse_with(b"*8\r\n", 1, small).await, Err(RespError::TooLarge));
        assert_eq!(parse_with(b"%4\r\n", 1, small).await, Err(RespError::TooLarge));
        assert_eq!(parse_with(b"*4294967296\r\n", 1, LIMITS).await, Err(RespError::TooLarge));
        assert_eq!(parse_with(b"%9223372036854775807\r\n", 1, LIMITS).await, Err(RespError::TooLarge));
        // Too many values in all.
        assert_eq!(parse_with(b"*3\r\n*3\r\n:1\r\n:1\r\n:1\r\n*2\r\n:1\r\n:1\r\n:1\r\n", 1, small).await, Err(RespError::TooLarge));
        assert!(parse_with(b"*3\r\n*3\r\n:1\r\n:1\r\n:1\r\n*1\r\n:1\r\n:1\r\n", 1, small).await.is_ok(), "eight values fit");
        // Too deep.
        assert_eq!(parse_with(b"*1\r\n*1\r\n*1\r\n:1\r\n", 1, small).await, Ok(Frame::Array(vec![Frame::Array(vec![Frame::Array(vec![Frame::Integer(1)])])])));
        assert_eq!(parse_with(b"*1\r\n*1\r\n*1\r\n*1\r\n:1\r\n", 1, small).await, Err(RespError::TooLarge));
        let deep: Vec<u8> = b"*1\r\n".repeat(100_000).into_iter().chain(b":1\r\n".iter().copied()).collect();
        assert_eq!(parse_with(&deep, 4096, LIMITS).await, Err(RespError::TooLarge));
        // Too many bytes for the reply, counted as they are read.
        assert_eq!(parse_with(b"*2\r\n$4\r\nabcd\r\n$4\r\nabcd\r\n", 2, Limits { reply: 20, ..small }).await, Err(RespError::TooLarge));
        // A header line without its end.
        let endless = vec![b'+'; MAX_LINE + 10];
        assert_eq!(parse_with(&endless, 4096, LIMITS).await, Err(RespError::TooLarge));
    }

    #[test]
    fn commands_are_arrays_of_bulk_strings() {
        assert_eq!(encode(&[b"GET", b"a b\r\n*1"]), b"*2\r\n$3\r\nGET\r\n$7\r\na b\r\n*1\r\n".to_vec());
        assert_eq!(encode(&[b"GET", b""]), b"*2\r\n$3\r\nGET\r\n$0\r\n\r\n".to_vec());
    }

    #[tokio::test]
    async fn a_pipeline_reads_replies_in_order() {
        let (client, mut server) = tokio::io::duplex(1 << 16);
        let peer = tokio::spawn(async move {
            let mut seen = vec![0u8; 64];
            let mut read = 0;
            while !seen[..read].ends_with(b"$1\r\nb\r\n") {
                read += server.read(&mut seen[read..]).await.unwrap();
            }
            server.write_all(b"+string\r\n+hash\r\n").await.unwrap();
            seen.truncate(read);
            seen
        });
        let mut connection = Connection::over(client, deadline());
        let replies = connection.pipeline(&[vec![&b"TYPE"[..], b"a"], vec![&b"TYPE"[..], b"b"]]).await.unwrap();
        assert_eq!(replies, [Frame::Simple(b"string".to_vec()), Frame::Simple(b"hash".to_vec())]);
        assert_eq!(peer.await.unwrap(), b"*2\r\n$4\r\nTYPE\r\n$1\r\na\r\n*2\r\n$4\r\nTYPE\r\n$1\r\nb\r\n".to_vec());
    }

    #[tokio::test]
    async fn a_silent_server_times_out() {
        let (client, _server) = tokio::io::duplex(1024);
        let mut connection = Connection::over(client, Instant::now() + std::time::Duration::from_millis(50));
        assert_eq!(connection.command(&[b"PING"]).await, Err(RespError::Timeout));
    }
}
