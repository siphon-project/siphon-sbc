//! TLS to Postgres over rustls: a [`MakeTlsConnect`] for tokio-postgres, and the channel binding SCRAM
//! needs to prove the server it authenticated to is the one the certificate names.
//!
//! Written here rather than taken from a crate: what a connector needs is the two traits below and one
//! hash, and the published adapters were either heavier than that or wrong about the hash.
//!
//! Verification is whatever the [`ClientConfig`] says. [`client_config`] gives rustls's webpki verifier,
//! which checks the chain against the roots and the certificate against the host connected to: what libpq
//! calls `sslmode=verify-full`.
//!
//! # Channel binding
//!
//! `tls-server-end-point` (RFC 5929 4.1) is a hash of the server's leaf certificate, with the digest of
//! the certificate's own signature algorithm, except that MD5 and SHA-1 are replaced by SHA-256. An
//! algorithm that names no single digest (Ed25519, RSASSA-PSS, whose digest is in its parameters) has no
//! binding, and neither has one this module does not know (SHA-224, which Postgres refuses too): a client
//! that asks for `channel_binding=require` then fails to authenticate, which is the right answer to a
//! binding it cannot compute.

use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use ring::digest;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

/// The ALPN protocol name Postgres 17 registers, which a server negotiating TLS directly requires.
pub const ALPN: &[u8] = b"postgresql";

/// Why a TLS connection to Postgres could not be made.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    /// The host is not a name or address a certificate can be checked against: a Unix socket's empty
    /// host, for instance.
    #[error("cannot check a certificate against the host {host:?}: {reason}")]
    ServerName { host: String, reason: String },
    #[error("TLS handshake with the database failed: {0}")]
    Handshake(io::Error),
}

/// Why the roots to verify the database's certificate with could not be read.
#[derive(Debug, thiserror::Error)]
pub enum RootsError {
    #[error("cannot read the database CA file {path}: {reason}")]
    Unreadable {
        path: std::path::PathBuf,
        reason: String,
    },
    #[error("the database CA file {path} holds no certificate")]
    Empty { path: std::path::PathBuf },
    #[error(
        "the database CA file {path} holds a certificate that cannot be a trust anchor: {reason}"
    )]
    Unusable {
        path: std::path::PathBuf,
        reason: String,
    },
    #[error("no TLS settings could be built: {0}")]
    Settings(String),
}

/// The roots: every certificate in the PEM file at `ca_file`, or the compiled-in web roots when there is
/// none. A file that cannot be read, holds no certificate or holds one that is not a usable trust anchor
/// is an error, never an empty store that would refuse every server for a reason nobody can see.
pub fn roots(ca_file: Option<&Path>) -> Result<RootCertStore, RootsError> {
    let Some(path) = ca_file else {
        return Ok(RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        });
    };
    let certificates = CertificateDer::pem_file_iter(path)
        .and_then(|certificates| certificates.collect::<Result<Vec<_>, _>>())
        .map_err(|error| RootsError::Unreadable {
            path: path.to_owned(),
            reason: error.to_string(),
        })?;
    if certificates.is_empty() {
        return Err(RootsError::Empty {
            path: path.to_owned(),
        });
    }
    let mut store = RootCertStore::empty();
    for certificate in certificates {
        store
            .add(certificate)
            .map_err(|error| RootsError::Unusable {
                path: path.to_owned(),
                reason: error.to_string(),
            })?;
    }
    Ok(store)
}

/// TLS settings that verify the server against `roots` and offer ALPN `postgresql`. The provider is
/// named (ring, the one cryptography implementation in the binary), not taken from rustls's
/// process-wide default, which another dependency could change under us.
#[allow(
    deprecated,
    reason = "rustls deprecated the ring provider for lacking post-quantum key exchange, which only aws-lc-rs has; the workspace has one cryptography implementation, ring, and a classical exchange is what a Postgres server offers"
)]
pub fn client_config(roots: RootCertStore) -> Result<ClientConfig, RootsError> {
    let mut config = ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|error| RootsError::Settings(error.to_string()))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![ALPN.to_vec()];
    Ok(config)
}

/// Makes a TLS connector per connection attempt. Cheap to clone.
#[derive(Clone)]
pub struct MakeRustls {
    config: Arc<ClientConfig>,
}

impl MakeRustls {
    pub fn new(config: ClientConfig) -> Self {
        Self {
            config: Arc::new(config),
        }
    }
}

impl<S> MakeTlsConnect<S> for MakeRustls
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = RustlsStream<S>;
    type TlsConnect = RustlsConnect;
    type Error = TlsError;

    /// Keeps the host and nothing more. tokio-postgres asks for a connector before it knows whether it
    /// will use one: for `sslmode=disable`, and for a Unix socket, whose host is empty. The host is only
    /// checked in [`RustlsConnect::connect`], which is reached when a handshake is really to happen.
    fn make_tls_connect(&mut self, host: &str) -> Result<RustlsConnect, TlsError> {
        Ok(RustlsConnect {
            config: Arc::clone(&self.config),
            host: host.to_owned(),
        })
    }
}

/// The connector for one connection attempt to one host.
pub struct RustlsConnect {
    config: Arc<ClientConfig>,
    host: String,
}

impl<S> TlsConnect<S> for RustlsConnect
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = RustlsStream<S>;
    type Error = TlsError;
    type Future = Pin<Box<dyn Future<Output = Result<RustlsStream<S>, TlsError>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            let name =
                ServerName::try_from(self.host.clone()).map_err(|error| TlsError::ServerName {
                    host: self.host,
                    reason: error.to_string(),
                })?;
            let stream = TlsConnector::from(self.config)
                .connect(name, stream)
                .await
                .map_err(TlsError::Handshake)?;
            Ok(RustlsStream { inner: stream })
        })
    }
}

/// A TLS connection to Postgres.
pub struct RustlsStream<S> {
    inner: tokio_rustls::client::TlsStream<S>,
}

impl<S> TlsStream for RustlsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn channel_binding(&self) -> ChannelBinding {
        let (_, connection) = self.inner.get_ref();
        let Some(leaf) = connection
            .peer_certificates()
            .and_then(|certificates| certificates.first())
        else {
            return ChannelBinding::none();
        };
        match end_point_hash(leaf.as_ref()) {
            Ok(Some(hash)) => ChannelBinding::tls_server_end_point(hash),
            Ok(None) => ChannelBinding::none(),
            Err(error) => {
                // rustls verified this certificate, so a parse failure here is this module's fault, not
                // the server's. Without a binding, `channel_binding=require` fails and says so.
                tracing::error!(%error, "cannot read the database certificate's signature algorithm for channel binding");
                ChannelBinding::none()
            }
        }
    }
}

impl<S> AsyncRead for RustlsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(context, buffer)
    }
}

impl<S> AsyncWrite for RustlsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(context, buffer)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(context)
    }
}

/// A certificate's DER that is not the structure RFC 5280 4.1 gives it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("malformed certificate: {0}")]
pub struct MalformedCertificate(&'static str);

/// The digest RFC 5929 4.1 hashes a certificate with, from its signature algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndPointDigest {
    Sha256,
    Sha384,
    Sha512,
}

// The signature algorithm identifiers, as the content octets of their DER OBJECT IDENTIFIER.
/// md5WithRSAEncryption, 1.2.840.113549.1.1.4.
const MD5_WITH_RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x04];
/// sha1WithRSAEncryption, 1.2.840.113549.1.1.5.
const SHA1_WITH_RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x05];
/// sha256WithRSAEncryption, 1.2.840.113549.1.1.11.
const SHA256_WITH_RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0B];
/// sha384WithRSAEncryption, 1.2.840.113549.1.1.12.
const SHA384_WITH_RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0C];
/// sha512WithRSAEncryption, 1.2.840.113549.1.1.13.
const SHA512_WITH_RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0D];
/// ecdsa-with-SHA1, 1.2.840.10045.4.1.
const ECDSA_WITH_SHA1: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x01];
/// ecdsa-with-SHA256, 1.2.840.10045.4.3.2.
const ECDSA_WITH_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
/// ecdsa-with-SHA384, 1.2.840.10045.4.3.3.
const ECDSA_WITH_SHA384: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x03];
/// ecdsa-with-SHA512, 1.2.840.10045.4.3.4.
const ECDSA_WITH_SHA512: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x04];

/// The digest for a signature algorithm OID, or `None` when it names no digest this binding uses.
pub fn end_point_digest(algorithm: &[u8]) -> Option<EndPointDigest> {
    match algorithm {
        MD5_WITH_RSA | SHA1_WITH_RSA | SHA256_WITH_RSA | ECDSA_WITH_SHA1 | ECDSA_WITH_SHA256 => {
            Some(EndPointDigest::Sha256)
        }
        SHA384_WITH_RSA | ECDSA_WITH_SHA384 => Some(EndPointDigest::Sha384),
        SHA512_WITH_RSA | ECDSA_WITH_SHA512 => Some(EndPointDigest::Sha512),
        _ => None,
    }
}

/// The `tls-server-end-point` binding of the DER certificate `certificate`, or `None` when its signature
/// algorithm gives it none.
pub fn end_point_hash(certificate: &[u8]) -> Result<Option<Vec<u8>>, MalformedCertificate> {
    let algorithm = signature_algorithm(certificate)?;
    let algorithm = match end_point_digest(algorithm) {
        Some(EndPointDigest::Sha256) => &digest::SHA256,
        Some(EndPointDigest::Sha384) => &digest::SHA384,
        Some(EndPointDigest::Sha512) => &digest::SHA512,
        None => return Ok(None),
    };
    Ok(Some(
        digest::digest(algorithm, certificate).as_ref().to_vec(),
    ))
}

/// The DER tag of a SEQUENCE.
const SEQUENCE: u8 = 0x30;
/// The DER tag of an OBJECT IDENTIFIER.
const OBJECT_IDENTIFIER: u8 = 0x06;

/// The OID content octets of `Certificate.signatureAlgorithm.algorithm`:
///
/// ```text
/// Certificate ::= SEQUENCE { tbsCertificate SEQUENCE, signatureAlgorithm AlgorithmIdentifier, ... }
/// AlgorithmIdentifier ::= SEQUENCE { algorithm OBJECT IDENTIFIER, parameters ANY OPTIONAL }
/// ```
pub fn signature_algorithm(certificate: &[u8]) -> Result<&[u8], MalformedCertificate> {
    let (certificate, rest) = element(certificate, SEQUENCE)?;
    if !rest.is_empty() {
        return Err(MalformedCertificate("bytes follow the certificate"));
    }
    let (_to_be_signed, rest) = element(certificate, SEQUENCE)?;
    let (identifier, _) = element(rest, SEQUENCE)?;
    let (algorithm, _) = element(identifier, OBJECT_IDENTIFIER)?;
    Ok(algorithm)
}

/// One TLV whose tag must be `tag`: its content, and what follows it.
fn element(input: &[u8], tag: u8) -> Result<(&[u8], &[u8]), MalformedCertificate> {
    let (&found, input) = input
        .split_first()
        .ok_or(MalformedCertificate("an element is missing"))?;
    if found != tag {
        return Err(MalformedCertificate("an element has the wrong type"));
    }
    let (&first, mut input) = input
        .split_first()
        .ok_or(MalformedCertificate("an element has no length"))?;
    let length = if first < 0x80 {
        usize::from(first)
    } else {
        // Long form: the low bits count the length's own bytes. 0x80 is BER's indefinite length, which
        // DER forbids; more than four bytes is a length no certificate has.
        let count = usize::from(first & 0x7F);
        if count == 0 || count > 4 {
            return Err(MalformedCertificate(
                "an element's length is not a DER length",
            ));
        }
        let (bytes, rest) = input
            .split_at_checked(count)
            .ok_or(MalformedCertificate("an element's length is cut short"))?;
        input = rest;
        bytes.iter().try_fold(0usize, |length, &byte| {
            length
                .checked_mul(256)
                .and_then(|length| length.checked_add(usize::from(byte)))
                .ok_or(MalformedCertificate("an element's length overflows"))
        })?
    };
    input.split_at_checked(length).ok_or(MalformedCertificate(
        "an element is longer than what holds it",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/database-tls")
            .join(name);
        std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// The hashes openssl computed for each leaf when the fixtures were made (`generate.sh`): never
    /// anything this module computed.
    fn openssl_hashes() -> Vec<(String, String, String)> {
        String::from_utf8(fixture("expected-end-point-hashes.txt"))
            .expect("utf-8")
            .lines()
            .map(|line| {
                let mut fields = line.split_whitespace();
                let mut next = || fields.next().expect("three fields").to_owned();
                (next(), next(), next())
            })
            .collect()
    }

    #[test]
    fn the_end_point_hash_of_each_leaf_is_the_one_openssl_computes() {
        let expected = openssl_hashes();
        let names: Vec<&str> = expected.iter().map(|(name, _, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "rsa-sha256",
                "rsa-sha1",
                "ecdsa-sha256",
                "ecdsa-sha384",
                "rsa-sha512"
            ]
        );
        for (name, digest, hash) in &expected {
            let ours = end_point_hash(&fixture(&format!("{name}.der")))
                .expect("well formed")
                .unwrap_or_else(|| panic!("{name} has a binding"));
            assert_eq!(hex(&ours), *hash, "{name} ({digest})");
        }
    }

    #[test]
    fn each_signature_algorithm_picks_the_digest_rfc_5929_gives_it() {
        for (name, digest) in [
            ("rsa-sha256", Some(EndPointDigest::Sha256)),
            // SHA-1 is replaced by SHA-256.
            ("rsa-sha1", Some(EndPointDigest::Sha256)),
            ("ecdsa-sha256", Some(EndPointDigest::Sha256)),
            ("ecdsa-sha384", Some(EndPointDigest::Sha384)),
            ("rsa-sha512", Some(EndPointDigest::Sha512)),
            ("rsa-pss", None),
            ("ed25519", None),
        ] {
            let certificate = fixture(&format!("{name}.der"));
            let algorithm = signature_algorithm(&certificate).expect("well formed");
            assert_eq!(end_point_digest(algorithm), digest, "{name}");
        }
        // The identifiers no fixture carries.
        assert_eq!(end_point_digest(MD5_WITH_RSA), Some(EndPointDigest::Sha256));
        assert_eq!(
            end_point_digest(ECDSA_WITH_SHA1),
            Some(EndPointDigest::Sha256)
        );
        assert_eq!(
            end_point_digest(SHA384_WITH_RSA),
            Some(EndPointDigest::Sha384)
        );
        assert_eq!(
            end_point_digest(ECDSA_WITH_SHA512),
            Some(EndPointDigest::Sha512)
        );
        // sha224WithRSAEncryption and ecdsa-with-SHA224: no binding.
        assert_eq!(
            end_point_digest(&[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0E]),
            None
        );
        assert_eq!(
            end_point_digest(&[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x01]),
            None
        );
    }

    #[test]
    fn ed25519_and_rsa_pss_have_no_binding() {
        for name in ["ed25519", "rsa-pss"] {
            assert_eq!(
                end_point_hash(&fixture(&format!("{name}.der"))),
                Ok(None),
                "{name}"
            );
        }
    }

    #[test]
    fn a_malformed_certificate_is_an_error_never_a_panic() {
        let good = fixture("rsa-sha256.der");
        // Every truncation of a real certificate, including the empty one.
        for length in 0..good.len() {
            assert!(
                signature_algorithm(&good[..length]).is_err(),
                "cut to {length} bytes"
            );
        }
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(signature_algorithm(&trailing).is_err());
        for (bytes, why) in [
            (
                &[0x30, 0x84, 0xFF, 0xFF, 0xFF, 0xFF][..],
                "a length past the end",
            ),
            (&[0x30, 0x85, 1, 0, 0, 0, 0][..], "a five-byte length"),
            (&[0x30, 0x80, 0, 0][..], "an indefinite length"),
            (
                &[0x30, 0x88, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF][..],
                "an eight-byte length",
            ),
            (&[0x31, 0x00][..], "a SET, not a SEQUENCE"),
            (&[0x02, 0x01, 0x00][..], "an INTEGER, not a SEQUENCE"),
            // A certificate whose tbsCertificate is fine but whose algorithm is not an OID.
            (
                &[0x30, 0x06, 0x30, 0x00, 0x30, 0x02, 0x05, 0x00][..],
                "a NULL, not an OID",
            ),
            // An AlgorithmIdentifier that is not a SEQUENCE.
            (
                &[0x30, 0x05, 0x30, 0x00, 0x06, 0x01, 0x2A][..],
                "an OID, not a SEQUENCE",
            ),
            (&[0x30, 0x02, 0x30, 0x00][..], "no signature algorithm"),
        ] {
            assert!(signature_algorithm(bytes).is_err(), "{why}");
            assert!(end_point_hash(bytes).is_err(), "{why}");
        }
    }

    #[test]
    fn the_long_form_length_is_read_as_its_bytes_say() {
        // 0x82 0x01 0x00: a 256-byte content.
        let mut input = vec![0x30, 0x82, 0x01, 0x00];
        input.extend(std::iter::repeat_n(0u8, 256));
        let (content, rest) = element(&input, SEQUENCE).expect("well formed");
        assert_eq!((content.len(), rest.len()), (256, 0));
        // One byte short.
        assert!(element(&input[..input.len() - 1], SEQUENCE).is_err());
    }

    #[test]
    fn a_ca_file_with_several_certificates_trusts_each() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/database-tls/ca-bundle.crt");
        assert_eq!(roots(Some(&path)).expect("roots").len(), 3);
        assert!(!roots(None).expect("web roots").is_empty());
    }

    #[test]
    fn a_ca_file_that_cannot_be_read_or_holds_no_certificate_is_an_error() {
        let directory = std::env::temp_dir().join(format!(
            "siphon-sbc-ca-{}",
            crate::random::random_hex(6).expect("random")
        ));
        std::fs::create_dir_all(&directory).expect("directory");
        let missing = directory.join("missing.crt");
        assert!(matches!(
            roots(Some(&missing)),
            Err(RootsError::Unreadable { .. })
        ));
        let empty = directory.join("empty.crt");
        std::fs::write(&empty, "not a certificate\n").expect("write");
        assert!(matches!(roots(Some(&empty)), Err(RootsError::Empty { .. })));
        let broken = directory.join("broken.crt");
        std::fs::write(
            &broken,
            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
        )
        .expect("write");
        assert!(roots(Some(&broken)).is_err());
        std::fs::remove_dir_all(&directory).expect("clean up");
    }

    #[test]
    fn a_connector_is_made_for_any_host_and_only_a_handshake_checks_it() {
        let mut make = MakeRustls::new(client_config(roots(None).expect("roots")).expect("config"));
        // A Unix socket's host is empty; making the connector must not fail on it.
        let connect = <MakeRustls as MakeTlsConnect<tokio::io::DuplexStream>>::make_tls_connect(
            &mut make, "",
        )
        .expect("made");
        let (stream, _other) = tokio::io::duplex(64);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        // Refused before a byte is sent: nothing answers on the other end, so a handshake would wait.
        let result = runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                TlsConnect::connect(connect, stream),
            )
            .await
        });
        assert!(
            matches!(result, Ok(Err(TlsError::ServerName { .. }))),
            "the empty host was not refused"
        );
    }

    #[test]
    fn the_settings_offer_alpn_postgresql() {
        let config = client_config(roots(None).expect("roots")).expect("config");
        assert_eq!(config.alpn_protocols, [b"postgresql".to_vec()]);
    }
}
