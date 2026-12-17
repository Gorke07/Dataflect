//! A TLS client certificate and its private key (`tlsClientCertificate`, `observeClientIdentityExchange` and
//! `requirePostgresClientIdentity` in `connections.go`).
//!
//! The identity must be presented on every connection: when the server does not ask for a certificate, or does not
//! accept this one's issuer or signature algorithm, the connection fails as a TLS failure.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine as _;
use rustls::client::ResolvesClientCert;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer};
use rustls::sign::CertifiedKey;
use x509_parser::certificate::X509Certificate;
use x509_parser::extensions::ParsedExtension;

use crate::tls::SetupError;

const MAX_CHAIN: usize = 32 * 1024;
const MAX_KEY: usize = 16 * 1024;

/// The certificate chain and key of a connection, checked as the Go driver checks them.
#[derive(Debug)]
pub struct Identity {
    key: Arc<CertifiedKey>,
    /// The raw issuer name of each certificate of the chain, leaf first.
    issuers: Vec<Vec<u8>>,
}

/// `decodeClientPEM`: one PEM block of `kind` at the start of `input`, and the input after it. The block must be
/// whole, without headers or a second `BEGIN` inside, and anything after it must start on a new line.
fn decode_pem<'a>(input: &'a str, kind: &str) -> Option<(Vec<u8>, &'a str)> {
    let begin = format!("-----BEGIN {kind}-----");
    let end = format!("-----END {kind}-----");
    let body = input.strip_prefix(&begin)?;
    let footer = body.find(&end)?;
    let encoded = &body[..footer];
    // As `pem.Decode`: the type line ends the line, and the footer starts one.
    if encoded.contains("-----BEGIN ") || encoded.contains(':') || !encoded.starts_with(['\r', '\n']) || !encoded.ends_with('\n') {
        return None;
    }
    let der: String = encoded.chars().filter(|char| !matches!(char, ' ' | '\t' | '\r' | '\n')).collect();
    let der = base64::engine::general_purpose::STANDARD.decode(der).ok()?;
    let trailing = &body[footer + end.len()..];
    let rest = trailing.trim();
    if !rest.is_empty() {
        let leading = trailing.trim_start_matches([' ', '\t', '\r', '\n']);
        if !trailing[..trailing.len() - leading.len()].contains('\n') {
            return None;
        }
    }
    Some((der, rest))
}

/// `tlsClientAuthAllowed`: no extended key usage, or client authentication or any usage among them.
fn client_auth_allowed(certificate: &X509Certificate<'_>) -> bool {
    match certificate.extended_key_usage() {
        Ok(Some(usage)) => usage.value.client_auth || usage.value.any,
        Ok(None) => true,
        Err(_) => false,
    }
}

/// Whether the key usage, when the certificate has one, allows digital signatures.
fn signing_allowed(certificate: &X509Certificate<'_>) -> bool {
    certificate.extensions().iter().all(|extension| match extension.parsed_extension() {
        ParsedExtension::KeyUsage(usage) => usage.flags == 0 || usage.digital_signature(),
        _ => true,
    })
}

impl Identity {
    /// The identity of `chain_pem` and `key_pem`, or a setup error that names none of the material.
    pub fn new(chain_pem: &str, key_pem: &str) -> Result<Self, SetupError> {
        if chain_pem.is_empty() || key_pem.is_empty() || chain_pem.len() > MAX_CHAIN || key_pem.len() > MAX_KEY {
            return Err(SetupError);
        }
        let mut chain = Vec::new();
        let mut input = chain_pem.trim();
        while !input.is_empty() {
            let (der, rest) = decode_pem(input, "CERTIFICATE").ok_or(SetupError)?;
            chain.push(der);
            input = rest;
        }
        if chain.is_empty() {
            return Err(SetupError);
        }
        let parsed = chain
            .iter()
            .map(|der| match x509_parser::parse_x509_certificate(der) {
                Ok((&[], certificate)) => Ok(certificate),
                _ => Err(SetupError),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let leaf = &parsed[0];
        if !client_auth_allowed(leaf) || !signing_allowed(leaf) {
            return Err(SetupError);
        }
        for (index, certificate) in parsed.iter().enumerate() {
            if !certificate.validity().is_valid() {
                return Err(SetupError);
            }
            if index > 0 {
                let child = &parsed[index - 1];
                if child.issuer().as_raw() != certificate.subject().as_raw()
                    || child.verify_signature(Some(certificate.public_key())).is_err()
                    || chain[index - 1] == chain[index]
                    || !client_auth_allowed(certificate)
                {
                    return Err(SetupError);
                }
            }
        }
        let trimmed = key_pem.trim();
        let key = [("PRIVATE KEY", 8), ("RSA PRIVATE KEY", 1), ("EC PRIVATE KEY", 1 << 8)]
            .into_iter()
            .find_map(|(kind, format)| match decode_pem(trimmed, kind) {
                Some((der, "")) => Some(match format {
                    8 => PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der)),
                    1 => PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(der)),
                    _ => PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(der)),
                }),
                _ => None,
            })
            .ok_or(SetupError)?;
        let provider = crate::tls::provider();
        let signing = provider.key_provider.load_private_key(key).map_err(|_| SetupError)?;
        let certificates: Vec<CertificateDer<'static>> = chain.iter().map(|der| CertificateDer::from(der.clone())).collect();
        let key = CertifiedKey::new(certificates, signing);
        key.keys_match().map_err(|_| SetupError)?;
        let issuers = parsed.iter().map(|certificate| certificate.issuer().as_raw().to_vec()).collect();
        Ok(Self { key: Arc::new(key), issuers })
    }
}

/// Hands the identity to the server that asks for it, and records whether it was presented (`SupportsCertificate`
/// and `observeClientIdentityExchange`).
#[derive(Debug)]
pub struct Presenter {
    identity: Identity,
    presented: AtomicBool,
}

impl Presenter {
    pub fn new(identity: Identity) -> Arc<Self> {
        Arc::new(Self { identity, presented: AtomicBool::new(false) })
    }

    /// Whether this handshake presented the identity.
    pub fn presented(&self) -> bool {
        self.presented.load(Ordering::SeqCst)
    }
}

impl ResolvesClientCert for Presenter {
    fn resolve(&self, root_hint_subjects: &[&[u8]], sigschemes: &[rustls::SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        self.presented.store(false, Ordering::SeqCst);
        let issuer_accepted =
            root_hint_subjects.is_empty() || self.identity.issuers.iter().any(|issuer| root_hint_subjects.iter().any(|accepted| accepted == issuer));
        if !issuer_accepted || self.identity.key.key.choose_scheme(sigschemes).is_none() {
            // Go fails the handshake here; sending no certificate ends in the same TLS failure, because the
            // connection is refused afterwards when nothing was presented.
            return None;
        }
        self.presented.store(true, Ordering::SeqCst);
        Some(self.identity.key.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pem_blocks_must_stand_alone() {
        let block = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----";
        assert_eq!(decode_pem(block, "CERTIFICATE"), Some((vec![0, 0, 0], "")));
        assert_eq!(decode_pem(&format!("{block}\r\n{block}"), "CERTIFICATE").map(|(_, rest)| rest), Some(block));
        assert!(decode_pem(&format!("{block} {block}"), "CERTIFICATE").is_none());
        assert!(decode_pem(&format!("{block}secret"), "CERTIFICATE").is_none());
        assert!(decode_pem("-----BEGIN CERTIFICATE-----\nProc-Type: 4\n\nAAAA\n-----END CERTIFICATE-----", "CERTIFICATE").is_none());
        assert!(decode_pem("-----BEGIN CERTIFICATE-----\nNOPE secret\n-----END CERTIFICATE-----", "CERTIFICATE").is_none());
        assert!(decode_pem(block, "PRIVATE KEY").is_none());
    }

    /// Certificates made with the `openssl` command: a CA, two clients, a server-only certificate and their keys.
    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let run = |args: &[&str]| {
                let output = std::process::Command::new("openssl").args(args).current_dir(dir.path()).output().unwrap();
                assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
            };
            std::fs::write(dir.path().join("ca.ext"), "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n").unwrap();
            std::fs::write(dir.path().join("client.ext"), "basicConstraints=CA:FALSE\nextendedKeyUsage=clientAuth\n").unwrap();
            std::fs::write(dir.path().join("server.ext"), "basicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n").unwrap();
            run(&[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "ca.key",
                "-out",
                "ca.pem",
                "-subj",
                "/CN=Test CA",
                "-days",
                "2",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-addext",
                "keyUsage=critical,keyCertSign,cRLSign",
            ]);
            for (name, ext) in [("client", "client.ext"), ("other", "client.ext"), ("server", "server.ext")] {
                run(&[
                    "req",
                    "-new",
                    "-newkey",
                    "rsa:2048",
                    "-nodes",
                    "-keyout",
                    &format!("{name}.key"),
                    "-out",
                    &format!("{name}.csr"),
                    "-subj",
                    &format!("/CN={name}"),
                ]);
                run(&[
                    "x509",
                    "-req",
                    "-in",
                    &format!("{name}.csr"),
                    "-CA",
                    "ca.pem",
                    "-CAkey",
                    "ca.key",
                    "-CAcreateserial",
                    "-out",
                    &format!("{name}.pem"),
                    "-days",
                    "2",
                    "-extfile",
                    ext,
                ]);
            }
            Self { dir }
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.path().join(name)).unwrap()
        }
    }

    /// `TestTLSClientCertificateValidation` in `client_certificate_test.go`.
    #[test]
    fn go_client_certificate_validation() {
        let fixture = Fixture::new();
        let (client, client_key, root) = (fixture.read("client.pem"), fixture.read("client.key"), fixture.read("ca.pem"));
        let (other, other_key, server, server_key) =
            (fixture.read("other.pem"), fixture.read("other.key"), fixture.read("server.pem"), fixture.read("server.key"));
        let valid_chain = format!("{client}{root}");
        let identity = Identity::new(&valid_chain, &client_key).unwrap();
        assert_eq!(identity.key.cert.len(), 2);
        Identity::new(&valid_chain.replace('\n', "\r\n"), &client_key.replace('\n', "\r\n")).unwrap();
        let body =
            |kind: &str, der: &[u8]| format!("-----BEGIN {kind}-----\n{}\n-----END {kind}-----\n", base64::engine::general_purpose::STANDARD.encode(der));
        for (name, chain, key) in [
            ("missing_leaf", String::new(), client_key.clone()),
            ("missing_key", valid_chain.clone(), String::new()),
            ("chain_limit", "X".repeat(MAX_CHAIN + 1), client_key.clone()),
            ("key_limit", valid_chain.clone(), "X".repeat(MAX_KEY + 1)),
            ("missing_cert_block", "   ".into(), client_key.clone()),
            ("bad_cert_block", format!("-----BEGIN CERTIFICATE-----\nNOPE secret\n-----END CERTIFICATE-----\n{valid_chain}"), "secret".into()),
            ("invalid_der", body("CERTIFICATE", b"secret"), client_key.clone()),
            ("trailing_data", format!("{valid_chain}secret"), client_key.clone()),
            ("reversed_chain", format!("{root}{client}"), client_key.clone()),
            ("extra_leaf", format!("{valid_chain}{other}"), client_key.clone()),
            ("server_use_only", server.clone(), server_key.clone()),
            ("invalid_key", valid_chain.clone(), "secret".into()),
            ("double_key", valid_chain.clone(), format!("{client_key}{other_key}")),
            ("encrypted_key", valid_chain.clone(), body("ENCRYPTED PRIVATE KEY", b"secret")),
            ("mismatched_key", valid_chain.clone(), other_key.clone()),
        ] {
            assert_eq!(Identity::new(&chain, &key).unwrap_err(), SetupError, "{name}");
        }
    }
}
