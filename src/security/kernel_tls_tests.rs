use std::sync::Arc;

use rustls::{
    crypto::CryptoProvider, CipherSuite, ClientConfig, ClientConnection, ConnectionTrafficSecrets,
    ExtractedSecrets, RootCertStore, ServerConfig, ServerConnection, SupportedCipherSuite,
};
use rustls_pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{client::TlsStream as ClientTlsStream, TlsConnector};

use super::{
    classify, close_notify_control, crypto_info, probe, records_for, startup_support, Control,
    KernelTlsStream, KernelTlsSupport, TlsCryptoInfo, CLOSE_NOTIFY, CMSG_HEADER_LEN, RECORD_ALERT,
};
use crate::security::lean_tls::LeanTlsStream;

/// Set in CI after `modprobe tls`: a kernel without TLS support then fails
/// the tests that need it, instead of skipping them.
const REQUIRE: &str = "SIGNAL_FISH_REQUIRE_KERNEL_TLS";

fn fixture(name: &str) -> String {
    format!("{}/tests/fixtures/tls/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn provider(suite: Option<CipherSuite>) -> Arc<CryptoProvider> {
    let mut provider = rustls::crypto::ring::default_provider();
    if let Some(suite) = suite {
        provider
            .cipher_suites
            .retain(|offered| offered.suite() == suite);
    }
    Arc::new(provider)
}

fn server_config(suite: Option<CipherSuite>) -> Arc<ServerConfig> {
    let chain = vec![CertificateDer::from_pem_file(fixture("server-cert.pem")).unwrap()];
    let key = PrivateKeyDer::from_pem_file(fixture("server-key.pem")).unwrap();
    let mut config = ServerConfig::builder_with_provider(provider(suite))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    config.enable_secret_extraction = true;
    Arc::new(config)
}

fn client_config(suite: Option<CipherSuite>, tls12_only: bool) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(fixture("cert.pem")).unwrap())
        .unwrap();
    let builder = ClientConfig::builder_with_provider(provider(suite));
    let builder = if tls12_only {
        builder.with_protocol_versions(&[&rustls::version::TLS12])
    } else {
        builder.with_safe_default_protocol_versions()
    };
    let mut config = builder
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.enable_secret_extraction = true;
    Arc::new(config)
}

fn name() -> ServerName<'static> {
    ServerName::try_from("localhost").unwrap()
}

const SUITES: [CipherSuite; 3] = [
    CipherSuite::TLS13_AES_128_GCM_SHA256,
    CipherSuite::TLS13_AES_256_GCM_SHA384,
    CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
];

/// The kernel's support, or `None` (the test skips) when the kernel has no
/// TLS support and CI did not require it.
fn kernel_support() -> Option<KernelTlsSupport> {
    let required = std::env::var_os(REQUIRE).is_some();
    match probe() {
        Ok(support) if support.any() => Some(support),
        result => {
            assert!(
                !required,
                "{REQUIRE} is set, but the kernel has no TLS support: {result:?}"
            );
            eprintln!("skipped: the kernel has no TLS support ({result:?})");
            None
        }
    }
}

/// Complete a handshake in memory, then take both ends' traffic secrets.
fn handshake_secrets(suite: CipherSuite) -> (ExtractedSecrets, ExtractedSecrets) {
    let mut server = ServerConnection::new(server_config(Some(suite))).unwrap();
    let mut client = ClientConnection::new(client_config(Some(suite), false), name()).unwrap();
    while server.is_handshaking()
        || client.is_handshaking()
        || server.wants_write()
        || client.wants_write()
    {
        let mut bytes = Vec::new();
        client.write_tls(&mut bytes).unwrap();
        server.read_tls(&mut bytes.as_slice()).unwrap();
        server.process_new_packets().unwrap();
        let mut bytes = Vec::new();
        server.write_tls(&mut bytes).unwrap();
        client.read_tls(&mut bytes.as_slice()).unwrap();
        client.process_new_packets().unwrap();
    }
    (
        rustls::Connection::Server(server)
            .dangerous_extract_secrets()
            .unwrap(),
        rustls::Connection::Client(client)
            .dangerous_extract_secrets()
            .unwrap(),
    )
}

/// The fields of a kernel key record, for comparison.
fn fields(info: &TlsCryptoInfo) -> (u16, u16, Vec<u8>, Vec<u8>, Vec<u8>, [u8; 8]) {
    match info {
        TlsCryptoInfo::Aes128Gcm(info) => (
            info.info.version,
            info.info.cipher_type,
            info.iv.to_vec(),
            info.key.to_vec(),
            info.salt.to_vec(),
            info.rec_seq,
        ),
        TlsCryptoInfo::Aes256Gcm(info) => (
            info.info.version,
            info.info.cipher_type,
            info.iv.to_vec(),
            info.key.to_vec(),
            info.salt.to_vec(),
            info.rec_seq,
        ),
        TlsCryptoInfo::Chacha20Poly1305(info) => (
            info.info.version,
            info.info.cipher_type,
            info.iv.to_vec(),
            info.key.to_vec(),
            info.salt.to_vec(),
            info.rec_seq,
        ),
    }
}

fn rustls_iv(secrets: &ConnectionTrafficSecrets) -> Vec<u8> {
    match secrets {
        ConnectionTrafficSecrets::Aes128Gcm { iv, .. }
        | ConnectionTrafficSecrets::Aes256Gcm { iv, .. }
        | ConnectionTrafficSecrets::Chacha20Poly1305 { iv, .. } => iv.as_ref().to_vec(),
        _ => unreachable!("only the three TLS 1.3 suites are offered"),
    }
}

/// Each end's transmit record is the other end's receive record, with the
/// IV split as the kernel takes it and the sequence number big-endian.
#[test]
fn key_records_match_both_ends_of_a_real_handshake() {
    for (suite, cipher_type, salt_len) in [
        (SUITES[0], nix::libc::TLS_CIPHER_AES_GCM_128, 4),
        (SUITES[1], nix::libc::TLS_CIPHER_AES_GCM_256, 4),
        (SUITES[2], nix::libc::TLS_CIPHER_CHACHA20_POLY1305, 0),
    ] {
        let (server, client) = handshake_secrets(suite);
        let server_tx = fields(&crypto_info(server.tx.0, &server.tx.1).unwrap());
        let client_rx = fields(&crypto_info(client.rx.0, &client.rx.1).unwrap());
        assert_eq!(server_tx, client_rx, "{suite:?}: server to client");
        let server_rx = fields(&crypto_info(server.rx.0, &server.rx.1).unwrap());
        let client_tx = fields(&crypto_info(client.tx.0, &client.tx.1).unwrap());
        assert_eq!(server_rx, client_tx, "{suite:?}: client to server");
        assert_ne!(server_tx.3, server_rx.3, "{suite:?}: two keys");

        let (version, kind, iv, _key, salt, rec_seq) = server_tx;
        assert_eq!(version, nix::libc::TLS_1_3_VERSION);
        assert_eq!(kind, cipher_type);
        assert_eq!(salt.len(), salt_len);
        let mut joined = salt.clone();
        joined.extend_from_slice(&iv);
        assert_eq!(joined, rustls_iv(&server.tx.1), "{suite:?}: salt and IV");
        assert_eq!(rec_seq, server.tx.0.to_be_bytes());
    }
}

#[test]
fn a_sequence_number_goes_to_the_kernel_big_endian() {
    let (server, _client) = handshake_secrets(SUITES[0]);
    let info = fields(&crypto_info(0x0102_0304_0506_0708, &server.tx.1).unwrap());
    assert_eq!(info.5, [1, 2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn records_that_are_not_application_data_end_reads_or_fail_them() {
    assert_eq!(
        classify(RECORD_ALERT, &[1, 0]).unwrap(),
        Control::CloseNotify
    );
    assert_eq!(
        classify(RECORD_ALERT, &[2, 0]).unwrap(),
        Control::CloseNotify
    );
    assert_eq!(classify(RECORD_ALERT, &[1, 90]).unwrap(), Control::Ignored);
    let fatal = classify(RECORD_ALERT, &[2, 40]).unwrap_err();
    assert_eq!(fatal.kind(), std::io::ErrorKind::ConnectionAborted);
    assert!(fatal.to_string().contains("40"), "{fatal}");
    for payload in [&[][..], &[1][..], &[1, 0, 0][..]] {
        let error = classify(RECORD_ALERT, payload).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{payload:?}");
    }
    let key_update = classify(22, &[24, 0, 0, 1, 0]).unwrap_err();
    assert_eq!(key_update.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        key_update.to_string().contains("key update"),
        "{key_update}"
    );
    for other in [20, 23, 99] {
        let error = classify(other, &[]).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{other}");
    }
}

/// One Linux `cmsghdr` (length, level, type) and the alert record type.
#[test]
fn the_close_notify_control_message_is_one_cmsghdr() {
    let word = std::mem::size_of::<usize>();
    let int = std::mem::size_of::<nix::libc::c_int>();
    assert_eq!(CMSG_HEADER_LEN, std::mem::size_of::<nix::libc::cmsghdr>());
    let control = close_notify_control();
    assert_eq!(control.len() % word, 0, "padded to the alignment of size_t");
    let (len, rest) = control.split_at(word);
    assert_eq!(
        usize::from_ne_bytes(len.try_into().unwrap()),
        CMSG_HEADER_LEN + 1
    );
    let (level, rest) = rest.split_at(int);
    assert_eq!(
        nix::libc::c_int::from_ne_bytes(level.try_into().unwrap()),
        nix::libc::SOL_TLS
    );
    let (kind, rest) = rest.split_at(int);
    assert_eq!(
        nix::libc::c_int::from_ne_bytes(kind.try_into().unwrap()),
        nix::libc::TLS_SET_RECORD_TYPE
    );
    assert_eq!(rest.first(), Some(&RECORD_ALERT));
    assert!(rest.iter().skip(1).all(|&byte| byte == 0), "zero padding");
}

#[test]
fn each_write_counts_the_records_the_kernel_makes() {
    assert_eq!(records_for(0), 1);
    assert_eq!(records_for(1), 1);
    assert_eq!(records_for(16_384), 1);
    assert_eq!(records_for(16_385), 2);
    assert_eq!(records_for(100_000), 7);
}

#[test]
fn only_tls13_suites_the_kernel_takes_can_move() {
    let all = KernelTlsSupport {
        aes_128_gcm: true,
        aes_256_gcm: true,
        chacha20_poly1305: true,
    };
    let provider = rustls::crypto::ring::default_provider();
    for suite in &provider.cipher_suites {
        let tls13 = suite.tls13().is_some();
        assert_eq!(all.takes(*suite), tls13, "{:?}", suite.suite());
        assert!(!KernelTlsSupport::default().takes(*suite));
    }
    let only_aes_128 = KernelTlsSupport {
        aes_128_gcm: true,
        ..KernelTlsSupport::default()
    };
    let takes = |wanted: CipherSuite| {
        provider
            .cipher_suites
            .iter()
            .find(|suite| suite.suite() == wanted)
            .is_some_and(|suite: &SupportedCipherSuite| only_aes_128.takes(*suite))
    };
    assert!(takes(SUITES[0]));
    assert!(!takes(SUITES[1]));
    assert!(!takes(SUITES[2]));
}

/// A lean stream and a tokio-rustls client over real TCP.
async fn connected(
    suite: Option<CipherSuite>,
    tls12_only: bool,
) -> (LeanTlsStream<TcpStream>, ClientTlsStream<TcpStream>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = async {
        let (tcp, _) = listener.accept().await.unwrap();
        LeanTlsStream::accept(tcp, server_config(None))
            .await
            .unwrap()
    };
    let client = async {
        let tcp = TcpStream::connect(address).await.unwrap();
        TlsConnector::from(client_config(suite, tls12_only))
            .connect(name(), tcp)
            .await
            .unwrap()
    };
    tokio::join!(server, client)
}

async fn echo_through(
    server: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    client: &mut ClientTlsStream<TcpStream>,
    len: usize,
) {
    let sent = (0..len)
        .map(|index| u8::try_from(index % 251).unwrap())
        .collect::<Vec<u8>>();
    let (_, received) = tokio::join!(
        async {
            client.write_all(&sent).await.unwrap();
            client.flush().await.unwrap();
        },
        async {
            let mut received = vec![0_u8; len];
            server.read_exact(&mut received).await.unwrap();
            received
        }
    );
    assert_eq!(received, sent, "client to server, {len} bytes");
    let (_, echoed) = tokio::join!(
        async {
            server.write_all(&received).await.unwrap();
            server.flush().await.unwrap();
        },
        async {
            let mut echoed = vec![0_u8; len];
            client.read_exact(&mut echoed).await.unwrap();
            echoed
        }
    );
    assert_eq!(echoed, sent, "server to client, {len} bytes");
}

async fn into_kernel(
    server: LeanTlsStream<TcpStream>,
    support: KernelTlsSupport,
) -> KernelTlsStream<TcpStream> {
    match server.into_kernel(support).await.unwrap() {
        Ok(kernel) => kernel,
        Err(_) => panic!("the stream stayed in user space"),
    }
}

/// Without a suite that the kernel takes, the stream stays in user space and
/// keeps working. This runs on every kernel.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_stream_the_kernel_cannot_take_stays_in_user_space() {
    let (server, mut client) = connected(None, false).await;
    let Err(mut server) = server
        .into_kernel(KernelTlsSupport::default())
        .await
        .unwrap()
    else {
        panic!("no suite is supported, so nothing moves");
    };
    echo_through(&mut server, &mut client, 20_000).await;
}

/// TLS 1.2 stays in user space even when the kernel takes every suite:
/// rustls and the kernel make TLS 1.2 nonces in different ways.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn tls12_stays_in_user_space() {
    let (server, mut client) = connected(None, true).await;
    let all = KernelTlsSupport {
        aes_128_gcm: true,
        aes_256_gcm: true,
        chacha20_poly1305: true,
    };
    let Err(mut server) = server.into_kernel(all).await.unwrap() else {
        panic!("TLS 1.2 must not move to the kernel");
    };
    echo_through(&mut server, &mut client, 20_000).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn data_crosses_the_kernel_in_both_directions_for_each_suite() {
    let Some(support) = kernel_support() else {
        return;
    };
    for suite in SUITES {
        let (server, mut client) = connected(Some(suite), false).await;
        if !support.takes(
            client
                .get_ref()
                .1
                .negotiated_cipher_suite()
                .expect("negotiated"),
        ) {
            eprintln!("skipped {suite:?}: the kernel does not take it");
            continue;
        }
        let mut server = into_kernel(server, support).await;
        assert_eq!(server.buffered_capacity(), 0, "no buffer after the switch");
        for len in [1, 100, 16_384, 16_385, 100_000] {
            echo_through(&mut server, &mut client, len).await;
        }
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn data_sent_with_the_handshake_reaches_the_first_read() {
    let Some(support) = kernel_support() else {
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = async {
        let (tcp, _) = listener.accept().await.unwrap();
        let lean = LeanTlsStream::accept(tcp, server_config(None))
            .await
            .unwrap();
        // Give the client's first record time to arrive with the handshake.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        into_kernel(lean, support).await
    };
    let client = async {
        let tcp = TcpStream::connect(address).await.unwrap();
        let mut client = TlsConnector::from(client_config(None, false))
            .connect(name(), tcp)
            .await
            .unwrap();
        client.write_all(b"early").await.unwrap();
        client.flush().await.unwrap();
        client
    };
    let (mut server, mut client) = tokio::join!(server, client);
    let mut early = [0_u8; 5];
    server.read_exact(&mut early).await.unwrap();
    assert_eq!(&early, b"early");
    echo_through(&mut server, &mut client, 1_000).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn close_notify_ends_reads_cleanly_in_both_directions() {
    let Some(support) = kernel_support() else {
        return;
    };
    let (server, mut client) = connected(None, false).await;
    let mut server = into_kernel(server, support).await;

    server.shutdown().await.unwrap();
    let mut rest = Vec::new();
    assert_eq!(
        client.read_to_end(&mut rest).await.unwrap(),
        0,
        "the client reads close_notify, not an unclean end"
    );

    client.shutdown().await.unwrap();
    let mut probe = [0_u8; 1];
    assert_eq!(server.read(&mut probe).await.unwrap(), 0);
    assert_eq!(
        server.read(&mut probe).await.unwrap(),
        0,
        "reads stay ended"
    );
    let write = server.write(b"late").await.unwrap_err();
    assert_eq!(write.kind(), std::io::ErrorKind::BrokenPipe);
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn tcp_end_without_close_notify_is_reported_once() {
    let Some(support) = kernel_support() else {
        return;
    };
    let (server, client) = connected(None, false).await;
    let mut server = into_kernel(server, support).await;
    let (mut tcp, _) = client.into_inner();
    tcp.shutdown().await.unwrap();

    let mut probe = [0_u8; 1];
    let unclean = server.read(&mut probe).await.unwrap_err();
    assert_eq!(unclean.kind(), std::io::ErrorKind::UnexpectedEof);
    assert_eq!(server.read(&mut probe).await.unwrap(), 0, "reported once");
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_key_update_from_the_peer_fails_the_read() {
    let Some(support) = kernel_support() else {
        return;
    };
    let (server, mut client) = connected(None, false).await;
    let mut server = into_kernel(server, support).await;
    client.get_mut().1.refresh_traffic_keys().unwrap();
    client.write_all(b"after the update").await.unwrap();
    client.flush().await.unwrap();

    let mut buf = [0_u8; 32];
    let error = server.read(&mut buf).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("key update"), "{error}");
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn the_built_in_acceptor_moves_streams_and_counts_them() {
    use axum_server::accept::{Accept, DefaultAcceptor};

    let Some(support) = kernel_support() else {
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let rustls_config = axum_server::tls_rustls::RustlsConfig::from_config(server_config(None));
    let acceptor = crate::security::BuiltInTlsAcceptor::new(DefaultAcceptor, rustls_config, true)
        .kernel_tls(Some(support));
    let moved_before = crate::security::KERNEL_TLS.moved();
    let server = async {
        let (tcp, _) = listener.accept().await.unwrap();
        let (mut stream, _service) = acceptor.accept(tcp, ()).await.unwrap();
        assert!(matches!(
            stream,
            crate::security::BuiltInTlsStream::Kernel(_)
        ));
        assert!(
            stream.peer_certificates().is_none(),
            "no client certificate"
        );
        let mut request = [0_u8; 4];
        stream.read_exact(&mut request).await.unwrap();
        stream.write_all(&request).await.unwrap();
        stream.flush().await.unwrap();
        stream
    };
    let client = async {
        let tcp = TcpStream::connect(address).await.unwrap();
        let mut tls = TlsConnector::from(client_config(None, false))
            .connect(name(), tcp)
            .await
            .unwrap();
        tls.write_all(b"ping").await.unwrap();
        tls.flush().await.unwrap();
        let mut echoed = [0_u8; 4];
        tls.read_exact(&mut echoed).await.unwrap();
        echoed
    };
    let (_stream, echoed) = tokio::join!(server, client);
    assert_eq!(&echoed, b"ping");
    assert!(crate::security::KERNEL_TLS.moved() > moved_before);
}

/// A connection that moved to the kernel keeps only the small kernel stream:
/// the lean stream is boxed in this build (#2023).
#[test]
fn a_moved_connection_keeps_no_lean_stream_space() {
    type Io = crate::websocket::CountingIo<TcpStream>;
    let built_in = std::mem::size_of::<crate::security::BuiltInTlsStream<Io>>();
    let kernel = std::mem::size_of::<KernelTlsStream<Io>>();
    let lean = std::mem::size_of::<LeanTlsStream<Io>>();
    assert!(
        built_in <= kernel + std::mem::size_of::<usize>(),
        "built-in {built_in} bytes, kernel {kernel} bytes"
    );
    assert!(
        lean > 4 * built_in,
        "lean {lean} bytes, built-in {built_in} bytes"
    );
}

/// Kernel TLS that is on stays on when the kernel takes no suite, so that
/// the metrics count each connection that stays in user space.
#[test]
fn kernel_tls_that_is_on_stays_on_without_kernel_support() {
    assert_eq!(startup_support(false), None);
    let support = startup_support(true).expect("on");
    if !probe().is_ok_and(|probed| probed.any()) {
        assert_eq!(support, KernelTlsSupport::default());
    }
}

/// A connection that stays in user space while kernel TLS is on counts as
/// kept. This runs on every kernel.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn the_built_in_acceptor_counts_connections_it_keeps() {
    use axum_server::accept::{Accept, DefaultAcceptor};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let rustls_config = axum_server::tls_rustls::RustlsConfig::from_config(server_config(None));
    let acceptor = crate::security::BuiltInTlsAcceptor::new(DefaultAcceptor, rustls_config, true)
        .kernel_tls(Some(KernelTlsSupport::default()));
    let kept_before = crate::security::KERNEL_TLS.kept();
    let server = async {
        let (tcp, _) = listener.accept().await.unwrap();
        let (stream, _service) = acceptor.accept(tcp, ()).await.unwrap();
        assert!(matches!(stream, crate::security::BuiltInTlsStream::Lean(_)));
        stream
    };
    let client = async {
        let tcp = TcpStream::connect(address).await.unwrap();
        TlsConnector::from(client_config(None, false))
            .connect(name(), tcp)
            .await
            .unwrap()
    };
    let (_stream, _client) = tokio::join!(server, client);
    assert!(crate::security::KERNEL_TLS.kept() > kept_before);
}

/// With the socket's send buffer full, shutdown waits until the socket takes
/// `close_notify`: the peer reads every byte, then a clean end, not TCP's end
/// alone.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn shutdown_with_a_full_send_buffer_still_sends_close_notify() {
    use std::task::Poll;
    use tokio::io::AsyncWrite;

    let Some(support) = kernel_support() else {
        return;
    };
    let (server, mut client) = connected(None, false).await;
    let mut server = into_kernel(server, support).await;

    // The client does not read yet, so the socket fills.
    let chunk = vec![7_u8; 16_384];
    let mut sent = 0_usize;
    loop {
        let written = std::future::poll_fn(|cx| {
            Poll::Ready(
                match std::pin::Pin::new(&mut server).poll_write(cx, &chunk) {
                    Poll::Ready(result) => Some(result.unwrap()),
                    Poll::Pending => None,
                },
            )
        })
        .await;
        match written {
            Some(written) => sent += written,
            None => break,
        }
        assert!(sent < 256 * 1024 * 1024, "the socket never filled");
    }

    let reader = async {
        let mut received = Vec::new();
        let result = client.read_to_end(&mut received).await;
        (result, received)
    };
    let (shutdown, (read, received)) = tokio::join!(server.shutdown(), reader);
    shutdown.unwrap();
    assert_eq!(
        read.expect("the client reads close_notify, not TCP's end alone"),
        sent
    );
    assert!(received.iter().all(|&byte| byte == 7));
}

/// A kernel TLS stream over plain TCP with `records` left for its key. Plain
/// TCP ignores the `SOL_TLS` control message, so a `close_notify` arrives as
/// its 2 plaintext bytes: the tests see whether shutdown sent it. This runs
/// on every kernel.
async fn stream_with_records(records: u64) -> (KernelTlsStream<TcpStream>, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (server, client) = tokio::join!(async { listener.accept().await.unwrap().0 }, async {
        TcpStream::connect(address).await.unwrap()
    });
    (
        KernelTlsStream::new(server, Vec::new(), 0, None, records),
        client,
    )
}

/// Writes leave the key's last record for `close_notify`, so the alert never
/// goes past the cipher suite's record limit.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn writes_leave_the_last_record_for_close_notify() {
    let (mut server, mut client) = stream_with_records(3).await;
    server.write_all(&[5; 1_000]).await.unwrap();
    server.write_all(&[6]).await.unwrap();
    let refused = server.write(&[7]).await.unwrap_err();
    assert!(refused.to_string().contains("record limit"), "{refused}");
    server.shutdown().await.unwrap();

    let mut received = Vec::new();
    client.read_to_end(&mut received).await.unwrap();
    assert_eq!(received.len(), 1_000 + 1 + CLOSE_NOTIFY.len());
    assert_eq!(received.get(1_001..), Some(&CLOSE_NOTIFY[..]));
}

/// A key with no record left sends no alert: shutdown ends TCP alone.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_key_with_no_record_left_sends_no_close_notify() {
    let (mut server, mut client) = stream_with_records(0).await;
    assert!(server.write(&[1]).await.is_err());
    server.shutdown().await.unwrap();

    let mut received = Vec::new();
    client.read_to_end(&mut received).await.unwrap();
    assert!(received.is_empty(), "{received:?}");
}

/// A write larger than the records left can carry writes what fits, and the
/// next write fails: the last record stays for `close_notify`.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_write_past_the_record_budget_writes_what_fits() {
    let (mut server, _client) = stream_with_records(2).await;
    let written = server.write(&[9; 40_000]).await.unwrap();
    assert!(
        (1..=16_384).contains(&written),
        "one data record carries at most 16,384 bytes: {written}"
    );
    let refused = server.write(&[9]).await.unwrap_err();
    assert!(refused.to_string().contains("record limit"), "{refused}");
}
