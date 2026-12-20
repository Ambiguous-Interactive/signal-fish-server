use std::sync::Arc;

#[cfg(feature = "tls")]
use std::{fs, io};

#[cfg(feature = "tls")]
use anyhow::{anyhow, Context, Result};

#[cfg(feature = "tls")]
use axum::{middleware::AddExtension, Extension};

#[cfg(feature = "tls")]
use axum_server::{accept::Accept, tls_rustls::RustlsConfig};

#[cfg(feature = "tls")]
use futures_util::future::BoxFuture;

#[cfg(feature = "tls")]
use rustls::{
    crypto::CryptoProvider,
    server::{danger::ClientCertVerifier, WebPkiClientVerifier},
    RootCertStore, ServerConfig as RustlsServerConfig,
};

#[cfg(feature = "tls")]
use rustls_pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};

#[cfg(feature = "tls")]
use crate::config::{ClientAuthMode, TlsCryptoProvider, TlsServerConfig};

#[cfg(feature = "tls")]
use sha2::{Digest, Sha256};

#[cfg(feature = "tls")]
use tokio::net::TcpStream;

#[cfg(feature = "tls")]
use tokio_rustls::server::TlsStream;

#[cfg(feature = "tls")]
use std::{
    pin::Pin,
    task::{Context as TaskContext, Poll},
    time::Duration,
};

#[cfg(feature = "tls")]
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[cfg(feature = "tls")]
use super::lean_tls::LeanTlsStream;

/// The transport under a built-in TLS stream: the accepted TCP stream. With
/// kernel TLS compiled in (#2023), it must also give its socket.
#[cfg(all(feature = "tls", feature = "tls-kernel", target_os = "linux"))]
pub trait TlsTransport:
    AsyncRead + AsyncWrite + Unpin + super::kernel_tls::KernelTlsSocket
{
}
#[cfg(all(feature = "tls", feature = "tls-kernel", target_os = "linux"))]
impl<T: AsyncRead + AsyncWrite + Unpin + super::kernel_tls::KernelTlsSocket> TlsTransport for T {}

/// The transport under a built-in TLS stream: the accepted TCP stream. With
/// kernel TLS compiled in (#2023), it must also give its socket.
#[cfg(all(feature = "tls", not(all(feature = "tls-kernel", target_os = "linux"))))]
pub trait TlsTransport: AsyncRead + AsyncWrite + Unpin {}
#[cfg(all(feature = "tls", not(all(feature = "tls-kernel", target_os = "linux"))))]
impl<T: AsyncRead + AsyncWrite + Unpin> TlsTransport for T {}

#[cfg(feature = "tls")]
use tower::Layer;

/// Header names an embedding layer may map to a SHA-256 certificate
/// fingerprint only after it has authenticated and stripped client-supplied
/// forwarding headers. Every entry must carry the lowercase hex digest itself,
/// never an encoded certificate. The built-in listener deliberately does not
/// consume these headers.
pub const CLIENT_FINGERPRINT_HEADER_CANDIDATES: &[&str] = &[
    "x-signalfish-client-cert-sha256",
    "x-forwarded-client-cert-sha256",
];

/// Connections whose record layer moved to the kernel, and connections that
/// stayed in user space although `security.transport.tls.kernel_tls` is on
/// (#2023). Process-wide, as the socket counters are.
pub(crate) static KERNEL_TLS: KernelTlsCounters = KernelTlsCounters::new();

/// Counters of kernel TLS hand-offs (#2023).
#[derive(Debug)]
pub(crate) struct KernelTlsCounters {
    moved: std::sync::atomic::AtomicU64,
    kept: std::sync::atomic::AtomicU64,
}

impl KernelTlsCounters {
    const fn new() -> Self {
        Self {
            moved: std::sync::atomic::AtomicU64::new(0),
            kept: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// A connection's record layer moved to the kernel.
    #[cfg_attr(
        not(all(feature = "tls-kernel", target_os = "linux")),
        allow(dead_code)
    )]
    pub(crate) fn record_moved(&self) {
        self.moved
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// A connection stayed in user space although kernel TLS is on.
    #[cfg_attr(
        not(all(feature = "tls-kernel", target_os = "linux")),
        allow(dead_code)
    )]
    pub(crate) fn record_kept(&self) {
        self.kept.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Connections whose record layer moved to the kernel.
    pub(crate) fn moved(&self) -> u64 {
        self.moved.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Connections that stayed in user space although kernel TLS is on.
    pub(crate) fn kept(&self) -> u64 {
        self.kept.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Verified client certificate fingerprint metadata propagated through request extensions.
#[derive(Debug, Clone)]
pub struct ClientCertificateFingerprint {
    /// Lowercase hexadecimal SHA-256 digest of the authenticated leaf certificate DER.
    pub fingerprint: Arc<str>,
    /// Origin of the verified value. Kept for source compatibility with embedded listeners.
    /// The built-in listener always uses `rustls-peer-certificate`, never an HTTP header.
    pub source_header: &'static str,
}

/// TLS connection metadata installed by the built-in listener after the rustls handshake.
///
/// `None` is meaningful for optional mTLS: the TLS connection is valid, but the client did not
/// present a certificate. The WebSocket token-binding policy decides whether that is acceptable.
#[cfg(feature = "tls")]
#[derive(Debug, Clone, Default)]
pub struct VerifiedClientCertificate(pub Option<ClientCertificateFingerprint>);

/// Acceptor wrapper that derives request identity exclusively from rustls's authenticated peer.
#[cfg(feature = "tls")]
#[derive(Debug, Clone)]
pub struct VerifiedClientCertificateAcceptor<A> {
    inner: A,
}

#[cfg(feature = "tls")]
impl<A> VerifiedClientCertificateAcceptor<A> {
    pub fn new(inner: A) -> Self {
        Self { inner }
    }
}

#[cfg(feature = "tls")]
impl<A, S, I> Accept<TcpStream, S> for VerifiedClientCertificateAcceptor<A>
where
    A: Accept<TcpStream, S, Stream = TlsStream<I>> + Clone + Send + Sync + 'static,
    A::Future: Send + 'static,
    A::Service: Send + 'static,
    S: Send + 'static,
    I: Send + 'static,
{
    type Stream = TlsStream<I>;
    type Service = AddExtension<A::Service, VerifiedClientCertificate>;
    type Future = BoxFuture<'static, io::Result<(Self::Stream, Self::Service)>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        let inner = self.inner.clone();

        Box::pin(async move {
            let (stream, service) = inner.accept(stream, service).await?;
            let verified = stream
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certificates| certificates.first())
                .and_then(client_certificate_fingerprint);
            let service = Extension(VerifiedClientCertificate(verified)).layer(service);
            Ok((stream, service))
        })
    }
}

/// The acceptor of the built-in TLS listener.
///
/// It completes the TLS handshake with the current certificate (so a reload
/// applies to new connections, #1975) and installs the client certificate
/// fingerprint as [`VerifiedClientCertificate`]. With `lean_buffers` the
/// stream holds no TLS buffer while the connection waits (#2019); without it,
/// the stream is tokio-rustls's buffered stream. With kernel TLS (#2023), a
/// lean stream gives its record layer to the kernel after the handshake.
#[cfg(feature = "tls")]
#[derive(Clone)]
pub struct BuiltInTlsAcceptor<A> {
    inner: A,
    config: RustlsConfig,
    lean_buffers: bool,
    handshake_timeout: Duration,
    #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
    kernel: Option<super::kernel_tls::KernelTlsSupport>,
}

#[cfg(feature = "tls")]
impl<A> BuiltInTlsAcceptor<A> {
    /// Accept with `inner`, then complete the TLS handshake with `config`.
    /// The handshake timeout is 10 seconds, as axum-server's acceptor uses.
    pub fn new(inner: A, config: RustlsConfig, lean_buffers: bool) -> Self {
        Self {
            inner,
            config,
            lean_buffers,
            handshake_timeout: Duration::from_secs(10),
            #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
            kernel: None,
        }
    }

    /// Give each lean stream's record layer to the kernel after the
    /// handshake, for the cipher suites in `support` (#2023). `None` turns
    /// kernel TLS off. A support that takes no suite keeps every stream in
    /// user space and counts each one as kept. The server config must allow
    /// secret extraction (`security.transport.tls.kernel_tls`).
    #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
    #[must_use]
    pub fn kernel_tls(mut self, support: Option<super::kernel_tls::KernelTlsSupport>) -> Self {
        self.kernel = support;
        self
    }

    /// Set the longest time that a TLS handshake can take.
    #[must_use]
    pub fn handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }
}

#[cfg(feature = "tls")]
impl<A, S> Accept<TcpStream, S> for BuiltInTlsAcceptor<A>
where
    A: Accept<TcpStream, S> + Clone + Send + Sync + 'static,
    A::Stream: TlsTransport + Send + 'static,
    A::Future: Send + 'static,
    A::Service: Send + 'static,
    S: Send + 'static,
{
    type Stream = BuiltInTlsStream<A::Stream>;
    type Service = AddExtension<A::Service, VerifiedClientCertificate>;
    type Future = BoxFuture<'static, io::Result<(Self::Stream, Self::Service)>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        let inner = self.inner.clone();
        let config = self.config.clone();
        let lean_buffers = self.lean_buffers;
        let handshake_timeout = self.handshake_timeout;
        #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
        let kernel = self.kernel;

        Box::pin(async move {
            let (stream, service) = inner.accept(stream, service).await?;
            let server_config = config.get_inner();
            let handshake = async move {
                if lean_buffers {
                    let stream = LeanTlsStream::accept(stream, server_config).await?;
                    #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
                    if let Some(support) = kernel {
                        return match stream.into_kernel(support).await? {
                            Ok(stream) => {
                                KERNEL_TLS.record_moved();
                                Ok(BuiltInTlsStream::Kernel(stream))
                            }
                            Err(stream) => {
                                KERNEL_TLS.record_kept();
                                Ok(BuiltInTlsStream::lean(stream))
                            }
                        };
                    }
                    Ok(BuiltInTlsStream::lean(stream))
                } else {
                    tokio_rustls::TlsAcceptor::from(server_config)
                        .accept(stream)
                        .await
                        .map(|stream| BuiltInTlsStream::Buffered(Box::new(stream)))
                }
            };
            let stream = tokio::time::timeout(handshake_timeout, handshake)
                .await
                .map_err(|elapsed| io::Error::new(io::ErrorKind::TimedOut, elapsed))??;
            let verified = stream
                .peer_certificates()
                .and_then(|certificates| certificates.first())
                .and_then(client_certificate_fingerprint);
            let service = Extension(VerifiedClientCertificate(verified)).layer(service);
            Ok((stream, service))
        })
    }
}

/// The lean variant's slot in [`BuiltInTlsStream`]. hyper boxes the whole
/// stream once at the upgrade, so without kernel TLS a second box would add
/// an allocation for no saving. With kernel TLS, most connections leave the
/// lean stream after the handshake: the box lets them keep only the small
/// kernel stream (#2023).
#[cfg(all(feature = "tls", not(all(feature = "tls-kernel", target_os = "linux"))))]
pub type LeanSlot<IO> = LeanTlsStream<IO>;
/// The lean variant's slot in [`BuiltInTlsStream`]: boxed, so that a
/// connection whose record layer moved to the kernel does not keep the
/// space of a lean stream (#2023).
#[cfg(all(feature = "tls-kernel", target_os = "linux"))]
pub type LeanSlot<IO> = Box<LeanTlsStream<IO>>;

/// A connection of the built-in TLS listener.
#[cfg(feature = "tls")]
#[cfg_attr(
    not(all(feature = "tls-kernel", target_os = "linux")),
    allow(clippy::large_enum_variant)
)]
pub enum BuiltInTlsStream<IO> {
    /// Holds no TLS buffer while the connection waits (#2019).
    Lean(LeanSlot<IO>),
    /// tokio-rustls's buffered stream, boxed so that the lean variant sets
    /// the size of this enum.
    Buffered(Box<TlsStream<IO>>),
    /// The kernel holds the record layer (#2023).
    #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
    Kernel(super::kernel_tls::KernelTlsStream<IO>),
}

#[cfg(feature = "tls")]
impl<IO> BuiltInTlsStream<IO> {
    /// Wrap a lean stream in its slot.
    fn lean(stream: LeanTlsStream<IO>) -> Self {
        #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
        let stream = Box::new(stream);
        Self::Lean(stream)
    }

    /// The certificate chain that the client presented, if any.
    pub fn peer_certificates(&self) -> Option<&[CertificateDer<'static>]> {
        match self {
            Self::Lean(stream) => stream.peer_certificates(),
            Self::Buffered(stream) => stream.get_ref().1.peer_certificates(),
            #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
            Self::Kernel(stream) => stream.peer_certificates(),
        }
    }
}

#[cfg(feature = "tls")]
impl<IO: TlsTransport> AsyncRead for BuiltInTlsStream<IO> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Lean(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Buffered(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
            #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
            Self::Kernel(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

#[cfg(feature = "tls")]
impl<IO: TlsTransport> AsyncWrite for BuiltInTlsStream<IO> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Lean(stream) => Pin::new(stream).poll_write(cx, data),
            Self::Buffered(stream) => Pin::new(stream.as_mut()).poll_write(cx, data),
            #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
            Self::Kernel(stream) => Pin::new(stream).poll_write(cx, data),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Lean(stream) => Pin::new(stream).poll_flush(cx),
            Self::Buffered(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
            #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
            Self::Kernel(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Lean(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Buffered(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
            #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
            Self::Kernel(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

#[cfg(feature = "tls")]
fn client_certificate_fingerprint(
    certificate: &CertificateDer<'_>,
) -> Option<ClientCertificateFingerprint> {
    let digest = Sha256::digest(certificate.as_ref());
    let mut encoded = String::with_capacity(digest.len().saturating_mul(2));
    for byte in digest {
        encoded.push(char::from_digit(u32::from(byte >> 4), 16)?);
        encoded.push(char::from_digit(u32::from(byte & 0x0f), 16)?);
    }

    Some(ClientCertificateFingerprint {
        fingerprint: Arc::from(encoded),
        source_header: "rustls-peer-certificate",
    })
}

#[cfg(feature = "tls")]
/// Build an [`axum_server`] TLS configuration based on the user-provided config.
pub fn build_rustls_config(tls: &TlsServerConfig) -> Result<RustlsConfig> {
    let server = Arc::new(build_server_config(tls)?);
    Ok(RustlsConfig::from_config(server))
}

/// Read the certificate chain, private key and client CA bundle again from
/// the paths in `tls`, and swap them into `config` (#1975).
///
/// New TLS handshakes present the new certificate. Open connections keep the
/// session they negotiated. When a file is missing or invalid, `config` is
/// not changed and keeps serving the old certificate. The file reads block,
/// so call this from a blocking task.
///
/// # Errors
///
/// Returns the same errors as [`build_rustls_config`].
#[cfg(feature = "tls")]
pub fn reload_rustls_config(config: &RustlsConfig, tls: &TlsServerConfig) -> Result<()> {
    let server = build_server_config(tls)?;
    config.reload_from_config(Arc::new(server));
    Ok(())
}

#[cfg(feature = "tls")]
fn build_server_config(tls: &TlsServerConfig) -> Result<RustlsServerConfig> {
    let cert_chain = load_cert_chain(tls)?;
    let private_key = load_private_key(tls)?;
    // Select our provider explicitly. Dev dependencies and downstream
    // embedders may enable another rustls provider in the unified graph; the
    // implicit builder panics when it cannot infer one global default.
    let provider = Arc::new(crypto_provider(tls.crypto_provider)?);
    let verifier = build_client_verifier(tls, Arc::clone(&provider))?;

    let mut config = RustlsServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("failed to configure safe default TLS protocol versions")?
        .with_client_cert_verifier(verifier)
        .with_single_cert(cert_chain, private_key)
        .map_err(|err| anyhow!("invalid TLS certificate/private key pair: {err}"))?;

    // HTTP/1.1 + HTTP/2 are enabled so reverse proxies can continue to negotiate either protocol.
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    // Kernel TLS takes the traffic keys from rustls after the handshake (#2023).
    config.enable_secret_extraction = tls.kernel_tls;

    Ok(config)
}

/// The rustls crypto provider that the configuration selects (#2041).
#[cfg(feature = "tls")]
fn crypto_provider(choice: TlsCryptoProvider) -> Result<CryptoProvider> {
    match choice {
        TlsCryptoProvider::Ring => Ok(rustls::crypto::ring::default_provider()),
        TlsCryptoProvider::AwsLcRs => aws_lc_rs_provider(),
    }
}

/// aws-lc-rs with ring's cipher suites and key exchange groups, in ring's
/// order. #2041 compares the providers' code, not the negotiated parameters:
/// the aws-lc-rs defaults would also offer X25519MLKEM768 key exchange.
#[cfg(feature = "tls-aws-lc-rs")]
fn aws_lc_rs_provider() -> Result<CryptoProvider> {
    let ring = rustls::crypto::ring::default_provider();
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    let cipher_suites = ring
        .cipher_suites
        .iter()
        .map(|wanted| {
            provider
                .cipher_suites
                .iter()
                .find(|suite| suite.suite() == wanted.suite())
                .copied()
                .ok_or_else(|| anyhow!("aws-lc-rs lacks the cipher suite {:?}", wanted.suite()))
        })
        .collect::<Result<Vec<_>>>()?;
    let kx_groups = ring
        .kx_groups
        .iter()
        .map(|wanted| {
            provider
                .kx_groups
                .iter()
                .find(|group| group.name() == wanted.name())
                .copied()
                .ok_or_else(|| {
                    anyhow!("aws-lc-rs lacks the key exchange group {:?}", wanted.name())
                })
        })
        .collect::<Result<Vec<_>>>()?;
    provider.cipher_suites = cipher_suites;
    provider.kx_groups = kx_groups;
    Ok(provider)
}

/// Validation refuses this configuration at startup; a direct caller of
/// [`build_rustls_config`] gets the same error.
#[cfg(all(feature = "tls", not(feature = "tls-aws-lc-rs")))]
fn aws_lc_rs_provider() -> Result<CryptoProvider> {
    Err(anyhow!(
        "security.transport.tls.crypto_provider=\"aws-lc-rs\" requires a binary compiled with \
         the `tls-aws-lc-rs` Cargo feature (rebuild with `--features tls-aws-lc-rs`)"
    ))
}

#[cfg(feature = "tls")]
fn load_cert_chain(tls: &TlsServerConfig) -> Result<Vec<CertificateDer<'static>>> {
    let cert_path = tls
        .certificate_path
        .as_ref()
        .ok_or_else(|| anyhow!("security.transport.tls.certificate_path must be set"))?;
    let data = fs::read(cert_path)
        .with_context(|| format!("failed to read TLS certificate chain at {cert_path}"))?;
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&data)
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("failed to parse TLS certificate chain at {cert_path}"))?;

    if certs.is_empty() {
        anyhow::bail!(
            "no certificates were found in security.transport.tls.certificate_path ({cert_path})"
        );
    }

    Ok(certs)
}

#[cfg(feature = "tls")]
fn load_private_key(tls: &TlsServerConfig) -> Result<PrivateKeyDer<'static>> {
    let key_path = tls
        .private_key_path
        .as_ref()
        .ok_or_else(|| anyhow!("security.transport.tls.private_key_path must be set"))?;
    let key_bytes = fs::read(key_path)
        .with_context(|| format!("failed to read TLS private key at {key_path}"))?;

    PrivateKeyDer::from_pem_slice(&key_bytes).with_context(|| {
        format!("no supported private key (pkcs8/pkcs1/sec1) was found in security.transport.tls.private_key_path ({key_path})")
    })
}

#[cfg(feature = "tls")]
fn build_client_verifier(
    tls: &TlsServerConfig,
    provider: Arc<CryptoProvider>,
) -> Result<Arc<dyn ClientCertVerifier>> {
    if matches!(tls.client_auth, ClientAuthMode::None) {
        return Ok(WebPkiClientVerifier::no_client_auth());
    }

    let ca_path = tls.client_ca_cert_path.as_ref().ok_or_else(|| {
        anyhow!(
            "security.transport.tls.client_ca_cert_path must be set when client_auth is {}",
            tls.client_auth
        )
    })?;
    let ca_bytes = fs::read(ca_path)
        .with_context(|| format!("failed to read client CA bundle at {ca_path}"))?;
    let mut store = RootCertStore::empty();
    let mut loaded = 0usize;
    for cert in CertificateDer::pem_slice_iter(&ca_bytes) {
        let cert = cert.with_context(|| {
            format!("failed to parse a certificate from {ca_path} for client auth")
        })?;
        store
            .add(cert)
            .map_err(|err| anyhow!("invalid client CA certificate in {ca_path}: {err}"))?;
        loaded = loaded.saturating_add(1);
    }

    if loaded == 0 {
        anyhow::bail!(
            "no certificates were loaded from security.transport.tls.client_ca_cert_path ({ca_path})"
        );
    }

    let builder = WebPkiClientVerifier::builder_with_provider(Arc::new(store), provider);
    let builder = if matches!(tls.client_auth, ClientAuthMode::Optional) {
        builder.allow_unauthenticated()
    } else {
        builder
    };
    let verifier = builder
        .build()
        .map_err(|err| anyhow!("failed to initialize client certificate verifier: {err}"))?;

    Ok(verifier)
}

#[cfg(all(test, feature = "tls"))]
mod tests {
    use super::client_certificate_fingerprint;
    use rustls_pki_types::CertificateDer;

    #[cfg(feature = "tls-aws-lc-rs")]
    #[test]
    fn aws_lc_rs_offers_ring_suites_and_groups_in_ring_order() {
        let ring = rustls::crypto::ring::default_provider();
        let aws = super::aws_lc_rs_provider().expect("aws-lc-rs has every ring parameter");
        let suites = |provider: &rustls::crypto::CryptoProvider| {
            provider
                .cipher_suites
                .iter()
                .map(|suite| suite.suite())
                .collect::<Vec<_>>()
        };
        let groups = |provider: &rustls::crypto::CryptoProvider| {
            provider
                .kx_groups
                .iter()
                .map(|group| group.name())
                .collect::<Vec<_>>()
        };
        assert_eq!(suites(&aws), suites(&ring));
        assert_eq!(groups(&aws), groups(&ring));
        assert!(!suites(&ring).is_empty() && !groups(&ring).is_empty());
    }

    #[test]
    fn certificate_fingerprint_is_lowercase_sha256_of_exact_der() {
        let certificate = CertificateDer::from(b"authenticated-leaf".to_vec());
        let fingerprint = client_certificate_fingerprint(&certificate);

        assert_eq!(
            fingerprint
                .as_ref()
                .map(|fingerprint| fingerprint.fingerprint.as_ref()),
            Some("8dd83ea96bac3f14faf9bf8815f141245166897c602eadbe5142f848521d3217")
        );
        assert_eq!(
            fingerprint.map(|fingerprint| fingerprint.source_header),
            Some("rustls-peer-certificate")
        );
    }
}
