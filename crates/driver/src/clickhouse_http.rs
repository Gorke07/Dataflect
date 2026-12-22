//! A small, strict HTTP/1.1 client for ClickHouse's HTTPS interface: one POST per TLS connection.
//!
//! The driver runs one operation per process and an operation sends a handful of requests, so every request gets its
//! own connection and asks the server to close it (`Connection: close`). That keeps the framing of one response from
//! ever leaking into the next, and closing early is how a read stops: ClickHouse cancels a read-only query whose
//! client went away (`cancel_http_readonly_queries_on_client_close`). Keep-alive would save a handshake per request at
//! the cost of draining every body that is stopped early, which is exactly the work a closed connection cancels.
//!
//! Only what ClickHouse sends is accepted: a `HTTP/1.1` or `HTTP/1.0` status line, at most [`MAX_HEADER_BYTES`] of
//! headers without folding, and a body framed by `Content-Length` or `Transfer-Encoding: chunked` (never both, never
//! by the end of the connection). No redirect is followed, no proxy is used and no compression is asked for. Every
//! step runs under the caller's deadline.

use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;

/// The most bytes the status line and headers of a response may take.
pub(crate) const MAX_HEADER_BYTES: usize = 16 * 1024;
/// The most header lines a response may have.
const MAX_HEADERS: usize = 64;
/// The longest chunk-size line, extensions included (ClickHouse sends none).
const MAX_CHUNK_LINE: usize = 32;
/// How long the TCP connection may take, as the other engines' connect timeout.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// How many bytes one read asks for.
const READ_BYTES: usize = 16 * 1024;

/// Why an exchange failed. Only the kind is kept: no server text reaches a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HttpError {
    /// The TCP connection could not be made, or broke.
    Connection,
    /// The TLS handshake failed: the certificate, its name or the protocol.
    Tls,
    /// The deadline passed.
    Timeout,
    /// The peer answered, but not with an HTTP response this client accepts.
    Malformed,
    /// A header section, line or body was larger than allowed.
    TooLarge,
}

/// A response whose status line and headers were read; its body is read on demand.
pub(crate) struct Response<S> {
    pub(crate) status: u16,
    headers: Vec<(String, String)>,
    pub(crate) body: Body<S>,
}

impl<S> Response<S> {
    /// The value of a header, by case-insensitive name, when it is sent exactly once.
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        let mut found = self.headers.iter().filter(|(key, _)| key.eq_ignore_ascii_case(name));
        let first = found.next()?;
        found.next().is_none().then_some(first.1.as_str())
    }
}

/// How the body ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    /// This many bytes are left.
    Length(u64),
    /// Inside a chunk with this many bytes left, or between chunks when zero.
    Chunked { left: u64, started: bool },
    /// The body ended as framed.
    Done,
}

/// A response body, read from the connection as it arrives and checked against its framing.
pub(crate) struct Body<S> {
    stream: S,
    deadline: Instant,
    /// Bytes read from the connection and not yet consumed.
    buffer: Vec<u8>,
    framing: Framing,
    /// Body bytes still allowed.
    allowance: u64,
    /// Decoded body bytes not yet handed out.
    pending: Vec<u8>,
}

impl<S: AsyncRead + Unpin> Body<S> {
    /// Read more bytes from the connection into the buffer; `false` at its end.
    async fn fill(&mut self) -> Result<bool, HttpError> {
        let mut chunk = [0u8; READ_BYTES];
        let read = tokio::time::timeout_at(self.deadline, self.stream.read(&mut chunk)).await.map_err(|_| HttpError::Timeout)?;
        let read = read.map_err(|_| HttpError::Connection)?;
        self.buffer.extend_from_slice(&chunk[..read]);
        Ok(read > 0)
    }

    /// The next decoded piece of the body, or `None` once it ended as framed. A connection that ends early is a
    /// broken connection, never the end of the body.
    async fn next_piece(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        loop {
            match self.framing {
                Framing::Done => return Ok(None),
                Framing::Length(0) => {
                    self.framing = Framing::Done;
                    return Ok(None);
                }
                Framing::Length(left) => {
                    if self.buffer.is_empty() && !self.fill().await? {
                        return Err(HttpError::Connection);
                    }
                    let take = self.buffer.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                    self.framing = Framing::Length(left - take as u64);
                    return self.hand_out(take);
                }
                Framing::Chunked { left: 0, started } => {
                    // A chunk ends with CRLF before the next size line; the first size line has none before it.
                    if started {
                        self.expect_crlf().await?;
                    }
                    let size = self.chunk_size().await?;
                    if size == 0 {
                        // No trailers: ClickHouse sends none, and a trailer could only add headers after the fact.
                        self.expect_crlf().await?;
                        self.framing = Framing::Done;
                        return Ok(None);
                    }
                    self.framing = Framing::Chunked { left: size, started: true };
                }
                Framing::Chunked { left, started } => {
                    if self.buffer.is_empty() && !self.fill().await? {
                        return Err(HttpError::Connection);
                    }
                    let take = self.buffer.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                    self.framing = Framing::Chunked { left: left - take as u64, started };
                    return self.hand_out(take);
                }
            }
        }
    }

    /// Take `count` buffered bytes as body bytes, within the allowance.
    fn hand_out(&mut self, count: usize) -> Result<Option<Vec<u8>>, HttpError> {
        if count as u64 > self.allowance {
            return Err(HttpError::TooLarge);
        }
        self.allowance -= count as u64;
        Ok(Some(self.buffer.drain(..count).collect()))
    }

    async fn expect_crlf(&mut self) -> Result<(), HttpError> {
        while self.buffer.len() < 2 {
            if !self.fill().await? {
                return Err(HttpError::Connection);
            }
        }
        if &self.buffer[..2] != b"\r\n" {
            return Err(HttpError::Malformed);
        }
        self.buffer.drain(..2);
        Ok(())
    }

    /// A chunk-size line: hexadecimal digits and CRLF, without extensions.
    async fn chunk_size(&mut self) -> Result<u64, HttpError> {
        let end = loop {
            if let Some(end) = self.buffer.windows(2).position(|pair| pair == b"\r\n") {
                break end;
            }
            if self.buffer.len() > MAX_CHUNK_LINE {
                return Err(HttpError::Malformed);
            }
            if !self.fill().await? {
                return Err(HttpError::Connection);
            }
        };
        let line: Vec<u8> = self.buffer.drain(..end + 2).take(end).collect();
        if line.is_empty() || line.len() > 15 || !line.iter().all(u8::is_ascii_hexdigit) {
            return Err(HttpError::Malformed);
        }
        let text = std::str::from_utf8(&line).map_err(|_| HttpError::Malformed)?;
        u64::from_str_radix(text, 16).map_err(|_| HttpError::Malformed)
    }

    /// The next line of the body without its `\n`, at most `limit` bytes, or `None` at the end of the body. A last
    /// line without a newline is still a line.
    pub(crate) async fn line(&mut self, limit: usize) -> Result<Option<Vec<u8>>, HttpError> {
        loop {
            if let Some(end) = self.pending.iter().position(|&byte| byte == b'\n') {
                if end > limit {
                    return Err(HttpError::TooLarge);
                }
                let line: Vec<u8> = self.pending.drain(..=end).take(end).collect();
                return Ok(Some(line));
            }
            if self.pending.len() > limit {
                return Err(HttpError::TooLarge);
            }
            match self.next_piece().await? {
                Some(piece) => self.pending.extend_from_slice(&piece),
                None if self.pending.is_empty() => return Ok(None),
                None => return Ok(Some(std::mem::take(&mut self.pending))),
            }
        }
    }

    /// The rest of the body, at most `limit` bytes.
    #[cfg(test)]
    pub(crate) async fn rest(&mut self, limit: usize) -> Result<Vec<u8>, HttpError> {
        let mut all = std::mem::take(&mut self.pending);
        while let Some(piece) = self.next_piece().await? {
            all.extend_from_slice(&piece);
            if all.len() > limit {
                return Err(HttpError::TooLarge);
            }
        }
        if all.len() > limit {
            return Err(HttpError::TooLarge);
        }
        Ok(all)
    }
}

/// A request: the path with its query string, the headers besides the framing ones, and the body.
pub(crate) struct Request<'a> {
    pub(crate) host: &'a str,
    pub(crate) port: u16,
    pub(crate) target: &'a str,
    pub(crate) headers: &'a [(&'a str, &'a str)],
    pub(crate) body: &'a [u8],
    /// The most body bytes the response may have.
    pub(crate) body_limit: u64,
}

/// Whether a header value can be written as is: no control character (a CR or LF would end the header), no DEL.
pub(crate) fn valid_header_value(value: &str) -> bool {
    !value.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
}

/// `%XX` for every byte but the unreserved ones, so a value can stand in a query string.
pub(crate) fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The bytes of a request.
fn encode(request: &Request<'_>) -> Result<Vec<u8>, HttpError> {
    let host = if request.host.contains(':') { format!("[{}]:{}", request.host, request.port) } else { format!("{}:{}", request.host, request.port) };
    let target_valid = request.target.starts_with('/') && request.target.bytes().all(|byte| byte.is_ascii_graphic());
    if !target_valid || !valid_header_value(&host) {
        return Err(HttpError::Malformed);
    }
    let mut head = format!("POST {} HTTP/1.1\r\nHost: {host}\r\n", request.target);
    for (name, value) in request.headers {
        if name.is_empty() || !name.bytes().all(token_byte) || !valid_header_value(value) {
            return Err(HttpError::Malformed);
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", request.body.len()));
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(request.body);
    Ok(bytes)
}

/// A `tchar` of RFC 9110.
fn token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

/// Send the request on `stream` and read the status line and headers of the response.
pub(crate) async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, request: &Request<'_>, deadline: Instant) -> Result<Response<S>, HttpError> {
    let bytes = encode(request)?;
    let write = async {
        stream.write_all(&bytes).await?;
        stream.flush().await
    };
    tokio::time::timeout_at(deadline, write).await.map_err(|_| HttpError::Timeout)?.map_err(|_| HttpError::Connection)?;
    let mut body = Body { stream, deadline, buffer: Vec::new(), framing: Framing::Done, allowance: request.body_limit, pending: Vec::new() };
    let end = loop {
        if let Some(end) = body.buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        if body.buffer.len() > MAX_HEADER_BYTES {
            return Err(HttpError::TooLarge);
        }
        if !body.fill().await? {
            // Nothing at all is a connection that broke; part of a head is a peer that does not speak HTTP.
            return Err(if body.buffer.is_empty() { HttpError::Connection } else { HttpError::Malformed });
        }
    };
    if end + 4 > MAX_HEADER_BYTES {
        return Err(HttpError::TooLarge);
    }
    let head: Vec<u8> = body.buffer.drain(..end + 4).take(end).collect();
    let (status, headers) = parse_head(&head)?;
    let response = Response { status, headers, body };
    let length = match response.header("Content-Length") {
        Some(value) => {
            Some(value.parse::<u64>().ok().filter(|_| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())).ok_or(HttpError::Malformed)?)
        }
        None if response.headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("Content-Length")) => return Err(HttpError::Malformed),
        None => None,
    };
    let chunked = match response.header("Transfer-Encoding") {
        Some(value) if value.eq_ignore_ascii_case("chunked") => true,
        Some(_) => return Err(HttpError::Malformed),
        None if response.headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("Transfer-Encoding")) => return Err(HttpError::Malformed),
        None => false,
    };
    let framing = match (length, chunked) {
        (Some(_), true) | (None, false) => return Err(HttpError::Malformed),
        (Some(length), false) => {
            if length > request.body_limit {
                return Err(HttpError::TooLarge);
            }
            Framing::Length(length)
        }
        (None, true) => Framing::Chunked { left: 0, started: false },
    };
    let mut response = response;
    response.body.framing = framing;
    Ok(response)
}

/// The status and headers of a response head (without its final CRLF CRLF).
fn parse_head(head: &[u8]) -> Result<(u16, Vec<(String, String)>), HttpError> {
    let text = std::str::from_utf8(head).map_err(|_| HttpError::Malformed)?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().ok_or(HttpError::Malformed)?;
    let rest = status_line.strip_prefix("HTTP/1.1 ").or_else(|| status_line.strip_prefix("HTTP/1.0 ")).ok_or(HttpError::Malformed)?;
    let code = rest.get(..3).filter(|code| code.bytes().all(|byte| byte.is_ascii_digit())).ok_or(HttpError::Malformed)?;
    if rest.len() > 3 && !rest[3..].starts_with(' ') {
        return Err(HttpError::Malformed);
    }
    let status: u16 = code.parse().map_err(|_| HttpError::Malformed)?;
    // An interim response would only come for an `Expect` this client never sends.
    if !(200..=599).contains(&status) {
        return Err(HttpError::Malformed);
    }
    let mut headers = Vec::new();
    for line in lines {
        if headers.len() == MAX_HEADERS {
            return Err(HttpError::TooLarge);
        }
        // Folded lines are obsolete and refused, as is a line without a name.
        let (name, value) = line.split_once(':').ok_or(HttpError::Malformed)?;
        if name.is_empty() || !name.bytes().all(token_byte) {
            return Err(HttpError::Malformed);
        }
        let value = value.trim_matches([' ', '\t']);
        if value.bytes().any(|byte| byte != b'\t' && (byte < 0x20 || byte == 0x7f)) {
            return Err(HttpError::Malformed);
        }
        headers.push((name.to_owned(), value.to_owned()));
    }
    Ok((status, headers))
}

/// The TLS stream of a request.
pub(crate) type TlsStream = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

/// Connect to the server over verified TLS, send the request and read the response head.
pub(crate) async fn post(
    config: Arc<rustls::ClientConfig>,
    name: rustls::pki_types::ServerName<'static>,
    request: &Request<'_>,
    deadline: Instant,
) -> Result<Response<TlsStream>, HttpError> {
    let connect_deadline = deadline.min(Instant::now() + CONNECT_TIMEOUT);
    let tcp = tokio::time::timeout_at(connect_deadline, tokio::net::TcpStream::connect((request.host, request.port)))
        .await
        .map_err(|_| HttpError::Timeout)?
        .map_err(|_| HttpError::Connection)?;
    let _ = tcp.set_nodelay(true);
    let connector = tokio_rustls::TlsConnector::from(config);
    let tls = tokio::time::timeout_at(deadline, connector.connect(name, tcp)).await.map_err(|_| HttpError::Timeout)?.map_err(|error| {
        // A failure of TLS itself carries the rustls error; anything else is the network under it.
        if error.get_ref().is_some_and(|inner| inner.is::<rustls::Error>()) { HttpError::Tls } else { HttpError::Connection }
    })?;
    exchange(tls, request, deadline).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(body_limit: u64) -> Request<'static> {
        Request { host: "127.0.0.1", port: 8443, target: "/?query_id=q", headers: &[("X-ClickHouse-User", "app")], body: b"SELECT 1", body_limit }
    }

    /// The response to a request, served from `reply` by a peer that reads the whole request first.
    async fn answer(reply: &[u8], body_limit: u64) -> (Result<Response<tokio::io::DuplexStream>, HttpError>, Vec<u8>) {
        let (client, mut server) = tokio::io::duplex(1 << 20);
        let reply = reply.to_vec();
        let peer = tokio::spawn(async move {
            let mut seen = Vec::new();
            let mut buffer = [0u8; 4096];
            while !seen.windows(4).any(|window| window == b"\r\n\r\n") || !seen.ends_with(b"SELECT 1") {
                let read = server.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                seen.extend_from_slice(&buffer[..read]);
            }
            server.write_all(&reply).await.unwrap();
            server.shutdown().await.unwrap();
            seen
        });
        let response = exchange(client, &request(body_limit), Instant::now() + std::time::Duration::from_secs(5)).await;
        let seen = peer.await.unwrap();
        (response, seen)
    }

    async fn body(reply: &[u8]) -> Result<Vec<u8>, HttpError> {
        let (response, _) = answer(reply, 1 << 20).await;
        response?.body.rest(1 << 20).await
    }

    #[tokio::test]
    async fn requests_are_framed_and_closed() {
        let (response, seen) = answer(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok", 1024).await;
        assert_eq!(response.unwrap().status, 200);
        assert_eq!(
            String::from_utf8(seen).unwrap(),
            "POST /?query_id=q HTTP/1.1\r\nHost: 127.0.0.1:8443\r\nX-ClickHouse-User: app\r\nContent-Length: 8\r\nConnection: close\r\n\r\nSELECT 1"
        );
        let ipv6 = Request { host: "::1", ..request(1) };
        assert!(String::from_utf8(encode(&ipv6).unwrap()).unwrap().contains("Host: [::1]:8443\r\n"));
    }

    #[test]
    fn header_injection_is_refused() {
        for value in ["a\r\nX-Evil: 1", "a\nb", "a\rb", "a\0b", "a\u{7f}", "tab\there"] {
            assert!(!valid_header_value(value), "{value:?}");
            let headers = [("X-ClickHouse-Key", value)];
            assert_eq!(encode(&Request { headers: &headers, ..request(1) }).err(), Some(HttpError::Malformed), "{value:?}");
        }
        assert!(valid_header_value("Pässwörd-1 !@#"));
        for target in ["/? a", "/?a\r\nb", "noslash"] {
            assert_eq!(encode(&Request { target, ..request(1) }).err(), Some(HttpError::Malformed), "{target:?}");
        }
        assert_eq!(encode(&Request { headers: &[("Bad Name", "v")], ..request(1) }).err(), Some(HttpError::Malformed));
        assert_eq!(percent_encode("a b&c=d/é\r\n~._-"), "a%20b%26c%3Dd%2F%C3%A9%0D%0A~._-");
    }

    #[tokio::test]
    async fn content_length_and_chunked_bodies_read_exactly() {
        assert_eq!(body(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello").await.unwrap(), b"hello");
        assert_eq!(body(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n1\r\n!\r\n0\r\n\r\n").await.unwrap(), b"hello!");
        assert_eq!(body(b"HTTP/1.1 200 OK\r\ntransfer-encoding: Chunked\r\n\r\nA\r\n0123456789\r\n0\r\n\r\n").await.unwrap(), b"0123456789");
        assert_eq!(body(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await.unwrap(), b"");
        // Lines straddle chunks; the last line needs no newline.
        let (response, _) = answer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\na\nb\r\n3\r\nc\nd\r\n0\r\n\r\n", 1024).await;
        let mut body = response.unwrap().body;
        assert_eq!(body.line(16).await.unwrap(), Some(b"a".to_vec()));
        assert_eq!(body.line(16).await.unwrap(), Some(b"bc".to_vec()));
        assert_eq!(body.line(16).await.unwrap(), Some(b"d".to_vec()));
        assert_eq!(body.line(16).await.unwrap(), None);
    }

    #[tokio::test]
    async fn truncated_bodies_are_broken_connections() {
        assert_eq!(body(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello").await, Err(HttpError::Connection));
        assert_eq!(body(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel").await, Err(HttpError::Connection));
        // A body that stops after a whole chunk, without the last chunk, did not end.
        assert_eq!(body(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n").await, Err(HttpError::Connection));
    }

    #[tokio::test]
    async fn malformed_responses_are_refused() {
        for reply in [
            &b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\nok"[..],
            b"HTTP/1.1 200 OK\r\n\r\nbody until close",
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\nok",
            b"HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: +2\r\n\r\nok",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nX-A: 1\r\n folded\r\nContent-Length: 0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nNo colon\r\nContent-Length: 0\r\n\r\n",
            b"HTTP/2 200\r\nContent-Length: 0\r\n\r\n",
            b"HTTP/1.1 100 Continue\r\nContent-Length: 0\r\n\r\n",
            b"HTTP/1.1 2000 OK\r\nContent-Length: 0\r\n\r\n",
            b"SSH-2.0-OpenSSH\r\n\r\n",
        ] {
            let (response, _) = answer(reply, 1024).await;
            assert_eq!(response.err(), Some(HttpError::Malformed), "{}", String::from_utf8_lossy(reply));
        }
        for reply in [
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;ext=1\r\nhello\r\n0\r\n\r\n"[..],
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhelloXX0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nTrailer: x\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10000000000000000\r\n",
        ] {
            assert_eq!(body(reply).await, Err(HttpError::Malformed), "{}", String::from_utf8_lossy(reply));
        }
        // A peer that closes without a byte is a broken connection, not a malformed answer.
        let (response, _) = answer(b"", 1024).await;
        assert_eq!(response.err(), Some(HttpError::Connection));
    }

    #[tokio::test]
    async fn oversized_heads_lines_and_bodies_are_refused() {
        let mut huge = b"HTTP/1.1 200 OK\r\nX-Big: ".to_vec();
        huge.extend(std::iter::repeat_n(b'a', MAX_HEADER_BYTES));
        huge.extend_from_slice(b"\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(answer(&huge, 1024).await.0.err(), Some(HttpError::TooLarge));
        let mut many = b"HTTP/1.1 200 OK\r\n".to_vec();
        for index in 0..=MAX_HEADERS {
            many.extend_from_slice(format!("X-{index}: v\r\n").as_bytes());
        }
        many.extend_from_slice(b"\r\n");
        assert_eq!(answer(&many, 1024).await.0.err(), Some(HttpError::TooLarge));
        // A declared length over the limit fails before reading; a chunked body fails once it passes the limit.
        assert_eq!(answer(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello world", 10).await.0.err(), Some(HttpError::TooLarge));
        let (response, _) = answer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nhello \r\n5\r\nworld\r\n0\r\n\r\n", 10).await;
        assert_eq!(response.unwrap().body.rest(1 << 20).await, Err(HttpError::TooLarge));
        let (response, _) = answer(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello world", 1024).await;
        assert_eq!(response.unwrap().body.line(4).await, Err(HttpError::TooLarge));
    }

    #[tokio::test]
    async fn headers_are_read_by_name_once() {
        let (response, _) =
            answer(b"HTTP/1.1 500 Internal Server Error\r\nX-ClickHouse-Exception-Code:  164 \r\nX-Twice: 1\r\nx-twice: 2\r\nContent-Length: 0\r\n\r\n", 1024)
                .await;
        let response = response.unwrap();
        assert_eq!(response.status, 500);
        assert_eq!(response.header("x-clickhouse-exception-code"), Some("164"));
        assert_eq!(response.header("X-Twice"), None);
        assert_eq!(response.header("X-Missing"), None);
    }

    #[tokio::test]
    async fn a_silent_server_times_out() {
        // The peer reads the request and never answers.
        let (client, mut server) = tokio::io::duplex(4096);
        let peer = tokio::spawn(async move {
            let mut buffer = [0u8; 4096];
            let _ = server.read(&mut buffer).await;
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            drop(server);
        });
        let started = std::time::Instant::now();
        let response = exchange(client, &request(1024), Instant::now() + std::time::Duration::from_millis(200)).await;
        assert_eq!(response.err(), Some(HttpError::Timeout));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        peer.abort();
        // And a body that stalls after its head times out too.
        let (client, mut server) = tokio::io::duplex(4096);
        let peer = tokio::spawn(async move {
            let mut buffer = [0u8; 4096];
            let _ = server.read(&mut buffer).await;
            server.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhel").await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        let mut response = exchange(client, &request(1024), Instant::now() + std::time::Duration::from_millis(200)).await.unwrap();
        assert_eq!(response.body.rest(1024).await, Err(HttpError::Timeout));
        peer.abort();
    }

    #[tokio::test]
    async fn a_closed_port_is_a_connection_failure() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let config = crate::tls::client_config(None, None).unwrap();
        let name = crate::tls::server_name("127.0.0.1").unwrap();
        let request = Request { port, ..request(1024) };
        let response = post(config, name, &request, Instant::now() + std::time::Duration::from_secs(5)).await;
        assert_eq!(response.err(), Some(HttpError::Connection));
    }
}
