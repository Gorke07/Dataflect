//! TLS for server connections (`tlsSettings` in `connections.go`): TLS 1.2 or later, the server's name or address
//! checked, and either the system's trust store or only the CA bundle of the connection.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use base64::Engine as _;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};

/// The largest CA bundle a connection may carry.
const MAX_CA_BUNDLE: usize = 32 * 1024;
const BEGIN_CERTIFICATE: &str = "-----BEGIN CERTIFICATE-----";
const END_CERTIFICATE: &str = "-----END CERTIFICATE-----";

/// The TLS settings could not be built. The native reply reports it as `tls_failed` without any detail.
#[derive(Debug, PartialEq, Eq)]
pub struct SetupError;

/// A TLS failure while connecting: the handshake, a certificate or the server's name. A network failure during the
/// handshake is not one; see [`is_tls_failure`].
#[derive(Debug)]
pub struct HandshakeError(std::io::Error);

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for HandshakeError {}

/// Whether `error` (or an error it wraps) is a failure of TLS itself rather than of the network under it.
pub fn is_tls_failure(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(error) = next {
        if let Some(HandshakeError(io)) = error.downcast_ref::<HandshakeError>() {
            return io.get_ref().is_some_and(|inner| inner.is::<rustls::Error>());
        }
        next = error.source();
    }
    false
}

pub(crate) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    // ring, as the rest of the app. Its default provider is deprecated only for lacking post-quantum key exchange.
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The trust anchors: the connection's CA bundle when it has one, otherwise the system's.
fn roots(ca_bundle: Option<&str>) -> Result<rustls::RootCertStore, SetupError> {
    let mut roots = rustls::RootCertStore::empty();
    match ca_bundle {
        Some(bundle) => {
            for certificate in ca_certificates(bundle)? {
                roots.add(certificate).map_err(|_| SetupError)?;
            }
        }
        None => {
            let system = rustls_native_certs::load_native_certs();
            let (added, _) = roots.add_parsable_certificates(system.certs);
            if added == 0 {
                return Err(SetupError);
            }
        }
    }
    Ok(roots)
}

/// The certificates of a CA bundle, with Go's rules: at most 32 KiB, only `CERTIFICATE` blocks without headers and
/// nothing between them but whitespace, each a CA certificate, and at least one.
pub fn ca_certificates(bundle: &str) -> Result<Vec<CertificateDer<'static>>, SetupError> {
    if bundle.len() > MAX_CA_BUNDLE {
        return Err(SetupError);
    }
    let mut certificates = Vec::new();
    let mut rest = bundle.trim();
    while !rest.is_empty() {
        let body = rest.strip_prefix(BEGIN_CERTIFICATE).ok_or(SetupError)?;
        let end = body.find(END_CERTIFICATE).ok_or(SetupError)?;
        let encoded = &body[..end];
        if encoded.contains(':') {
            return Err(SetupError);
        }
        let der: String = encoded.chars().filter(|char| !char.is_ascii_whitespace()).collect();
        let der = base64::engine::general_purpose::STANDARD.decode(der).map_err(|_| SetupError)?;
        let (trailing, certificate) = x509_parser::parse_x509_certificate(&der).map_err(|_| SetupError)?;
        if !trailing.is_empty() || !certificate.is_ca() {
            return Err(SetupError);
        }
        certificates.push(CertificateDer::from(der));
        rest = body[end + END_CERTIFICATE.len()..].trim_start();
    }
    if certificates.is_empty() {
        return Err(SetupError);
    }
    Ok(certificates)
}

/// The client TLS configuration for a server connection, presenting the client identity when there is one.
pub fn client_config(ca_bundle: Option<&str>, identity: Option<Arc<crate::identity::Presenter>>) -> Result<Arc<rustls::ClientConfig>, SetupError> {
    let provider = provider();
    let roots = Arc::new(roots(ca_bundle)?);
    let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(roots, provider.clone()).build().map_err(|_| SetupError)?;
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|_| SetupError)?
        .with_webpki_verifier(verifier);
    let config = match identity {
        Some(presenter) => {
            let mut config = builder.with_client_cert_resolver(presenter);
            // A resumed session would skip this handshake's certificate exchange.
            config.resumption = rustls::client::Resumption::disabled();
            config
        }
        None => builder.with_no_client_auth(),
    };
    Ok(Arc::new(config))
}

/// The server name the certificate must match: the host as entered, a DNS name or an IP address.
pub fn server_name(host: &str) -> Result<ServerName<'static>, SetupError> {
    ServerName::try_from(host.to_owned()).map_err(|_| SetupError)
}

/// TLS for tokio-postgres, after PostgreSQL's `SSLRequest`.
#[derive(Clone)]
pub struct PostgresTls {
    config: Arc<rustls::ClientConfig>,
    name: ServerName<'static>,
    identity: Option<Arc<crate::identity::Presenter>>,
}

impl PostgresTls {
    pub fn new(config: Arc<rustls::ClientConfig>, name: ServerName<'static>, identity: Option<Arc<crate::identity::Presenter>>) -> Self {
        Self { config, name, identity }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> MakeTlsConnect<S> for PostgresTls {
    type Stream = Stream<S>;
    type TlsConnect = Self;
    type Error = HandshakeError;

    fn make_tls_connect(&mut self, _: &str) -> Result<Self, HandshakeError> {
        // The name was fixed from the connection's host when the settings were checked.
        Ok(self.clone())
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> TlsConnect<S> for PostgresTls {
    type Stream = Stream<S>;
    type Error = HandshakeError;
    type Future = Pin<Box<dyn Future<Output = Result<Stream<S>, HandshakeError>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            let connector = tokio_rustls::TlsConnector::from(self.config);
            let stream = connector.connect(self.name, stream).await.map_err(HandshakeError)?;
            // The handshake is complete before the startup packet: refuse a session that did not exchange the
            // configured client identity (`requirePostgresClientIdentity`).
            if self.identity.as_ref().is_some_and(|identity| !identity.presented()) {
                return Err(HandshakeError(std::io::Error::other(rustls::Error::General("the client certificate was not presented".into()))));
            }
            Ok(Stream(stream))
        })
    }
}

pub struct Stream<S>(tokio_rustls::client::TlsStream<S>);

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for Stream<S> {
    fn poll_read(mut self: Pin<&mut Self>, context: &mut Context<'_>, buffer: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(context, buffer)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for Stream<S> {
    fn poll_write(mut self: Pin<&mut Self>, context: &mut Context<'_>, buffer: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(context, buffer)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(context)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream for Stream<S> {
    fn channel_binding(&self) -> ChannelBinding {
        // SCRAM channel binding is not offered; SCRAM-SHA-256 without it still runs inside the verified TLS session.
        ChannelBinding::none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_trust_store_loads() {
        // Without this, every connection without its own CA bundle would fail as a TLS error.
        assert!(client_config(None, None).is_ok());
    }

    #[test]
    fn ca_bundles_follow_go_rules() {
        assert_eq!(ca_certificates(""), Err(SetupError));
        assert_eq!(ca_certificates("   \n"), Err(SetupError));
        assert_eq!(ca_certificates("not pem"), Err(SetupError));
        assert_eq!(ca_certificates(&"a".repeat(MAX_CA_BUNDLE + 1)), Err(SetupError));
        assert_eq!(ca_certificates(&format!("{BEGIN_CERTIFICATE}\nProc-Type: 4,ENCRYPTED\nAAAA\n{END_CERTIFICATE}")), Err(SetupError));
        assert_eq!(ca_certificates(&format!("{BEGIN_CERTIFICATE}\nAAAA\n{END_CERTIFICATE}")), Err(SetupError));
    }
}
