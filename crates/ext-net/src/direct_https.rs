//! A single HTTPS origin with explicitly provisioned TLS roots.
//!
//! The caller must establish device authority for the origin and roots. This
//! client does not implement the extension network authorization policy.

use std::sync::Arc;
use std::time::Duration;

use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Method, StatusCode};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::{Cancel, Error, Outgoing, ResponseBody, Target, exchange_tls, guard, target};

const REQUEST_BYTES: usize = 4096;
const RESPONSE_BYTES: u64 = 4096;
const MAX_TRUST_ROOTS: usize = 16;
const TIMEOUT: Duration = Duration::from_secs(5);

/// Direct, hostname-verified HTTP/1.1. No proxies, redirects, or ambient TLS roots.
pub struct DirectHttps {
    origin: Target,
    tls: Arc<rustls::ClientConfig>,
}

/// A supported direct HTTPS request, with no body unless explicitly provided.
pub enum Request {
    Get,
    Post,
    PostJson(Vec<u8>),
}

impl DirectHttps {
    pub fn new(origin: &str, ca_pem: &str) -> Result<Self, Error> {
        if origin.len() > 512 || origin.trim() != origin || origin.contains(['?', '#']) || !origin.starts_with("https://") {
            return Err(invalid_origin());
        }
        let origin = target::parse(origin).map_err(|_| invalid_origin())?;
        if origin.path != "/"
            || origin.host.len() > 253
            || !origin.host.split('.').all(|label| {
                let bytes = label.as_bytes();
                bytes.len() <= 63 && bytes.first().is_some_and(u8::is_ascii_alphanumeric) && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
            })
        {
            return Err(invalid_origin());
        }
        let roots = trust_roots(ca_pem)?;
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|_| invalid_roots())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self { origin, tls: Arc::new(tls) })
    }

    /// Normalized HTTPS origin used to bind a durable delivery stream.
    pub fn origin(&self) -> String {
        self.origin.url()
    }

    /// Send one request. Only HTTP 200 accepts a response.
    pub async fn request(&self, path: &str, installation: &str, token: &str, request: Request) -> Result<Vec<u8>, Error> {
        if !path.starts_with('/')
            || path.len() > 128
            || !path.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_'))
            || matches!(&request, Request::PostJson(body) if body.len() > REQUEST_BYTES)
        {
            return Err(Error::Invalid("Invalid direct HTTPS request.".into()));
        }
        let mut headers = HeaderMap::new();
        let mut auth = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| Error::Invalid("Invalid authentication header.".into()))?;
        auth.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, auth);
        let installation = HeaderValue::from_str(installation).map_err(|_| Error::Invalid("Invalid installation header.".into()))?;
        headers.insert("x-dataflect-installation", installation);
        headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
        let (method, body) = match request {
            Request::PostJson(bytes) => {
                headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
                (Method::POST, Outgoing::Full(Some(bytes.into())))
            }
            Request::Get => (Method::GET, Outgoing::Empty),
            Request::Post => (Method::POST, Outgoing::Empty),
        };

        let target = Target { path: path.into(), ..self.origin.clone() };
        let url = target.url();
        let deadline = Instant::now() + TIMEOUT;
        let cancel = Cancel::new();
        let response = guard(
            async {
                let stream = TcpStream::connect((target.host.as_str(), target.port)).await.map_err(|_| Error::Other("Could not connect.".into()))?;
                exchange_tls(stream, self.tls.clone(), &target, &method, &headers, body).await
            },
            deadline,
            &cancel,
            &url,
        )
        .await?;
        if response.status() != StatusCode::OK {
            return Err(Error::Other("The HTTPS server rejected the request.".into()));
        }
        ResponseBody { incoming: response.into_body(), received: 0, limit: RESPONSE_BYTES, deadline, cancel, url }.bytes().await
    }
}

fn trust_roots(pem: &str) -> Result<rustls::RootCertStore, Error> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut roots = rustls::RootCertStore::empty();
    let mut remaining = pem.trim_start_matches([' ', '\t', '\r', '\n']);
    while !remaining.is_empty() {
        if roots.len() == MAX_TRUST_ROOTS {
            return Err(invalid_roots());
        }
        let body = remaining.strip_prefix(BEGIN).ok_or_else(invalid_roots)?;
        let body = body.strip_prefix("\r\n").or_else(|| body.strip_prefix('\n')).ok_or_else(invalid_roots)?;
        let (encoded, tail) = body.split_once(END).ok_or_else(invalid_roots)?;
        if !encoded.ends_with('\n')
            || !encoded.lines().all(|line| !line.is_empty() && line.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')))
        {
            return Err(invalid_roots());
        }
        // Decode only the checked block. The PEM iterator otherwise skips
        // non-certificate sections, including private keys in public input.
        let (block, _) = remaining.split_at(remaining.len() - tail.len());
        let certificate = CertificateDer::from_pem_slice(block.as_bytes()).map_err(|_| invalid_roots())?;
        roots.add(certificate).map_err(|_| invalid_roots())?;
        remaining = tail.trim_start_matches([' ', '\t', '\r', '\n']);
    }
    if roots.is_empty() {
        return Err(invalid_roots());
    }
    Ok(roots)
}

fn invalid_origin() -> Error {
    Error::Invalid("A direct HTTPS origin must have a hostname and no path, query, or fragment.".into())
}

fn invalid_roots() -> Error {
    Error::Invalid("The provisioned TLS trust roots are invalid.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_https_rejects_untrusted_origin_forms_and_requires_a_ca() {
        for url in [
            "http://audit.example.test",
            "https://user:pass@audit.example.test",
            "https://audit.example.test/path",
            "https://audit.example.test/?lookup",
            "https://audit.example.test/#fragment",
            "https://audit.example.test:0",
            " https://audit.example.test",
        ] {
            assert!(matches!(DirectHttps::new(url, ""), Err(error) if error == invalid_origin()), "accepted origin {url}");
        }
        assert!(matches!(DirectHttps::new("https://audit.example.test", ""), Err(error) if error == invalid_roots()));
    }
}
