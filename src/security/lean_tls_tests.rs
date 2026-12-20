use std::{sync::Arc, time::Duration};

use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls_pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName};
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio_rustls::{client::TlsStream as ClientTlsStream, TlsConnector};

use super::{LeanTlsStream, Progress, Want, READ_SIZE};

const PIPE: usize = 64 * 1024;

fn fixture(name: &str) -> String {
    format!("{}/tests/fixtures/tls/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn server_config() -> Arc<ServerConfig> {
    let chain = vec![CertificateDer::from_pem_file(fixture("server-cert.pem")).unwrap()];
    let key = PrivateKeyDer::from_pem_file(fixture("server-key.pem")).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Arc::new(config)
}

fn client_config(trusted: bool) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    if trusted {
        roots
            .add(CertificateDer::from_pem_file(fixture("cert.pem")).unwrap())
            .unwrap();
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Arc::new(
        ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

async fn connected() -> (LeanTlsStream<DuplexStream>, ClientTlsStream<DuplexStream>) {
    let (server_io, client_io) = duplex(PIPE);
    let connector = TlsConnector::from(client_config(true));
    let name = ServerName::try_from("localhost").unwrap();
    let (server, client) = tokio::join!(
        LeanTlsStream::accept(server_io, server_config()),
        connector.connect(name, client_io),
    );
    (server.unwrap(), client.unwrap())
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|index| u8::try_from(index % 251).unwrap() ^ seed)
        .collect::<Vec<u8>>()
}

/// Poll one read with nothing to read: the stream parks and frees its
/// buffers.
async fn assert_parks_without_buffers(server: &mut LeanTlsStream<DuplexStream>) {
    let mut probe = [0_u8; 1];
    let read = server.read(&mut probe);
    tokio::pin!(read);
    assert!(futures_util::poll!(read.as_mut()).is_pending());
    assert_eq!(
        server.buffered_capacity(),
        0,
        "a waiting stream holds no TLS buffer"
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn round_trips_every_size_and_holds_no_buffer_while_waiting() {
    let (mut server, mut client) = connected().await;
    assert_parks_without_buffers(&mut server).await;
    for (index, len) in [1, 100, 1_500, 16_384, 16_385, 70_000, 200_000]
        .into_iter()
        .enumerate()
    {
        let seed = u8::try_from(index).unwrap();
        let sent = pattern(len, seed);
        let writer = async {
            client.write_all(&sent).await.unwrap();
            client.flush().await.unwrap();
        };
        let mut received = vec![0_u8; len];
        let (_, read) = tokio::join!(writer, server.read_exact(&mut received));
        read.unwrap();
        assert_eq!(received, sent, "client to server, {len} bytes");

        let reply = pattern(len, seed.wrapping_add(100));
        let writer = async {
            server.write_all(&reply).await.unwrap();
            server.flush().await.unwrap();
        };
        let mut echoed = vec![0_u8; len];
        let (_, read) = tokio::join!(writer, client.read_exact(&mut echoed));
        read.unwrap();
        assert_eq!(echoed, reply, "server to client, {len} bytes");
        assert_parks_without_buffers(&mut server).await;
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn small_reads_return_every_byte_in_order() {
    let (mut server, mut client) = connected().await;
    let mut sent = Vec::new();
    for seed in 1..=3 {
        let record = pattern(5_000, seed);
        client.write_all(&record).await.unwrap();
        client.flush().await.unwrap();
        sent.extend_from_slice(&record);
    }
    let mut received = Vec::new();
    let mut chunk = [0_u8; 7];
    while received.len() < sent.len() {
        let read = server.read(&mut chunk).await.unwrap();
        assert!(read > 0, "the stream ended early");
        received.extend_from_slice(&chunk[..read]);
    }
    assert_eq!(received, sent);
    assert_parks_without_buffers(&mut server).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_write_between_reads_keeps_the_waiting_records_in_order() {
    let (mut server, mut client) = connected().await;
    let mut sent = Vec::new();
    for seed in 1..=4 {
        let record = pattern(900, seed);
        client.write_all(&record).await.unwrap();
        client.flush().await.unwrap();
        sent.extend_from_slice(&record);
    }
    let mut first = [0_u8; 1];
    server.read_exact(&mut first).await.unwrap();

    // The other records wait in the stream. The writer must take them out
    // of rustls before it can encrypt, and must not lose or reorder them.
    server.write_all(b"pong").await.unwrap();
    server.flush().await.unwrap();
    let mut pong = [0_u8; 4];
    client.read_exact(&mut pong).await.unwrap();
    assert_eq!(&pong, b"pong");

    let mut rest = vec![0_u8; sent.len() - 1];
    server.read_exact(&mut rest).await.unwrap();
    assert_eq!(first[0], sent[0]);
    assert_eq!(rest, sent[1..]);
    assert_parks_without_buffers(&mut server).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn key_updates_from_the_client_keep_both_directions_working() {
    let (mut server, mut client) = connected().await;
    for round in 0..3_u8 {
        client.get_mut().1.refresh_traffic_keys().unwrap();
        let sent = pattern(2_000, round);
        client.write_all(&sent).await.unwrap();
        client.flush().await.unwrap();
        let mut received = vec![0_u8; sent.len()];
        server.read_exact(&mut received).await.unwrap();
        assert_eq!(received, sent);

        // rustls answers the update with its own; the client reads the
        // reply with the new keys.
        let reply = pattern(3_000, round.wrapping_add(7));
        server.write_all(&reply).await.unwrap();
        server.flush().await.unwrap();
        let mut echoed = vec![0_u8; reply.len()];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, reply);
    }
}

/// A read that returns data can leave a later control record in the input,
/// and the next write can be the call that processes it. That write frees the
/// input, so the connection holds no input buffer while it waits.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_write_that_drains_the_input_frees_it() {
    let (mut server, mut client) = connected().await;
    let sent = pattern(100, 3);
    client.write_all(&sent).await.unwrap();
    // The KeyUpdate goes out after the data, in the same flush.
    client.get_mut().1.refresh_traffic_keys().unwrap();
    client.flush().await.unwrap();
    let mut received = vec![0_u8; sent.len()];
    server.read_exact(&mut received).await.unwrap();
    assert_eq!(received, sent);
    assert!(
        server.incoming_len > server.incoming_start,
        "the KeyUpdate waits in the input after the read"
    );
    server.write_all(b"reply").await.unwrap();
    assert_eq!(server.incoming_len, server.incoming_start);
    assert_eq!(
        server.incoming.capacity(),
        0,
        "the write frees the drained input"
    );
    server.flush().await.unwrap();
    let mut echoed = [0_u8; 5];
    client.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"reply");
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn close_notify_ends_reads_cleanly_in_both_directions() {
    let (mut server, mut client) = connected().await;
    client.write_all(b"last").await.unwrap();
    client.shutdown().await.unwrap();
    let mut received = Vec::new();
    server.read_to_end(&mut received).await.unwrap();
    assert_eq!(received, b"last");
    let mut after = [0_u8; 1];
    assert_eq!(server.read(&mut after).await.unwrap(), 0);

    // This side can still write after the peer's close_notify.
    server.write_all(b"bye").await.unwrap();
    server.shutdown().await.unwrap();
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).await.unwrap();
    assert_eq!(reply, b"bye");
    assert!(server.write_all(b"late").await.is_err());
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn tcp_end_without_close_notify_is_reported_once() {
    let (mut server, client) = connected().await;
    let (client_io, _) = client.into_inner();
    drop(client_io);
    let mut buf = [0_u8; 16];
    let error = server.read(&mut buf).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    assert_eq!(server.read(&mut buf).await.unwrap(), 0);
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_client_that_rejects_the_certificate_fails_the_handshake() {
    let (server_io, client_io) = duplex(PIPE);
    let connector = TlsConnector::from(client_config(false));
    let name = ServerName::try_from("localhost").unwrap();
    let (server, client) = tokio::join!(
        LeanTlsStream::accept(server_io, server_config()),
        connector.connect(name, client_io),
    );
    assert!(client.is_err(), "the client does not trust the server");
    let error = server.err().expect("the server sees the client's alert");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn plaintext_http_fails_the_handshake_with_an_alert() {
    let (server_io, mut client_io) = duplex(PIPE);
    let accept = tokio::spawn(LeanTlsStream::accept(server_io, server_config()));
    client_io
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let error = tokio::time::timeout(Duration::from_secs(5), accept)
        .await
        .unwrap()
        .unwrap()
        .err()
        .expect("plaintext is not TLS");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    // rustls answers a record it cannot parse with a fatal alert.
    let mut alert = Vec::new();
    client_io.read_to_end(&mut alert).await.unwrap();
    assert_eq!(alert.first(), Some(&21), "an alert record: {alert:?}");
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn the_built_in_acceptor_serves_both_stream_kinds() {
    use axum_server::accept::{Accept, DefaultAcceptor};
    use tokio::net::{TcpListener, TcpStream};

    for lean_buffers in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let rustls_config = axum_server::tls_rustls::RustlsConfig::from_config(server_config());
        let acceptor =
            crate::security::BuiltInTlsAcceptor::new(DefaultAcceptor, rustls_config, lean_buffers);
        let server = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let (mut stream, _service) = acceptor.accept(tcp, ()).await.unwrap();
            assert_eq!(
                matches!(stream, crate::security::BuiltInTlsStream::Lean(_)),
                lean_buffers
            );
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
            let connector = TlsConnector::from(client_config(true));
            let mut tls = connector
                .connect(ServerName::try_from("localhost").unwrap(), tcp)
                .await
                .unwrap();
            tls.write_all(b"ping").await.unwrap();
            tls.flush().await.unwrap();
            let mut echoed = [0_u8; 4];
            tls.read_exact(&mut echoed).await.unwrap();
            echoed
        };
        let (_stream, echoed) = tokio::join!(server, client);
        assert_eq!(&echoed, b"ping", "lean_buffers = {lean_buffers}");
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_forged_record_fails_the_stream_once_and_for_all() {
    let (mut server, client) = connected().await;
    let (mut client_io, _) = client.into_inner();
    // An application-data record that the client's keys did not make.
    let mut forged = vec![23, 3, 3, 0, 40];
    forged.extend_from_slice(&[0x5a; 40]);
    client_io.write_all(&forged).await.unwrap();

    let mut buf = [0_u8; 16];
    let error = server.read(&mut buf).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    // The stream does not drive rustls again: in a debug build, rustls
    // asserts that it sends at most one fatal alert.
    let again = server.read(&mut buf).await.unwrap_err();
    assert_eq!(again.kind(), std::io::ErrorKind::BrokenPipe);
    let write = server.write_all(b"late").await.unwrap_err();
    assert_eq!(write.kind(), std::io::ErrorKind::BrokenPipe);
    server.shutdown().await.unwrap();
    assert_eq!(server.buffered_capacity(), 0);
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn mixed_record_sizes_in_one_flight_arrive_whole() {
    let (mut server, mut client) = connected().await;
    // Small records first, so a large record crosses the end of the input
    // buffer while processed records still fill its front.
    let mut sent = Vec::new();
    for (seed, len) in [(1, 100), (2, 50), (3, 16_000), (4, 10), (5, 9_000), (6, 3)] {
        let record = pattern(len, seed);
        client.write_all(&record).await.unwrap();
        sent.extend_from_slice(&record);
    }
    client.flush().await.unwrap();
    let mut received = vec![0_u8; sent.len()];
    server.read_exact(&mut received).await.unwrap();
    assert_eq!(received, sent);
    assert_parks_without_buffers(&mut server).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn the_client_certificate_reaches_the_stream() {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut client_roots = RootCertStore::empty();
    client_roots
        .add(CertificateDer::from_pem_file(fixture("cert.pem")).unwrap())
        .unwrap();
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(client_roots),
        Arc::clone(&provider),
    )
    .build()
    .unwrap();
    let server_config = ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![CertificateDer::from_pem_file(fixture("server-cert.pem")).unwrap()],
            PrivateKeyDer::from_pem_file(fixture("server-key.pem")).unwrap(),
        )
        .unwrap();
    let client_certificate = CertificateDer::from_pem_file(fixture("client-101-cert.pem")).unwrap();
    let mut server_roots = RootCertStore::empty();
    server_roots
        .add(CertificateDer::from_pem_file(fixture("cert.pem")).unwrap())
        .unwrap();
    let client_config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(server_roots)
        .with_client_auth_cert(
            vec![client_certificate.clone()],
            PrivateKeyDer::from_pem_file(fixture("client-101-key.pem")).unwrap(),
        )
        .unwrap();

    let (server_io, client_io) = duplex(PIPE);
    let (server, client) = tokio::join!(
        LeanTlsStream::accept(server_io, Arc::new(server_config)),
        TlsConnector::from(Arc::new(client_config))
            .connect(ServerName::try_from("localhost").unwrap(), client_io),
    );
    let (server, _client) = (server.unwrap(), client.unwrap());
    assert_eq!(server.peer_certificates(), Some(&[client_certificate][..]));
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn plaintext_the_reader_has_not_taken_is_held_until_it_is() {
    let (mut server, mut client) = connected().await;
    client.write_all(&pattern(3_000, 9)).await.unwrap();
    client.flush().await.unwrap();
    let mut first = [0_u8; 10];
    server.read_exact(&mut first).await.unwrap();
    assert!(
        server.buffered_capacity() >= 2_990,
        "the rest of the record waits in the stream"
    );
    let mut rest = vec![0_u8; 2_990];
    server.read_exact(&mut rest).await.unwrap();
    assert_parks_without_buffers(&mut server).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn writes_wait_when_64_kib_of_ciphertext_waits_for_the_socket() {
    let (server_io, client_io) = duplex(1_024);
    let connector = TlsConnector::from(client_config(true));
    let (server, client) = tokio::join!(
        LeanTlsStream::accept(server_io, server_config()),
        connector.connect(ServerName::try_from("localhost").unwrap(), client_io),
    );
    let (mut server, _client) = (server.unwrap(), client.unwrap());
    // The client does not read, so the pipe fills after 1 KiB. The stream
    // takes data until 64 KiB of ciphertext waits, as rustls's buffer limit,
    // and then makes the writer wait.
    for seed in 1..=7 {
        tokio::time::timeout(
            Duration::from_secs(5),
            server.write_all(&pattern(8 * 1024, seed)),
        )
        .await
        .expect("the stream takes data while less than 64 KiB waits")
        .unwrap();
    }
    let data = pattern(512 * 1024, 3);
    let write = tokio::time::timeout(Duration::from_millis(200), server.write_all(&data)).await;
    assert!(write.is_err(), "the write waits for the socket");
    let unsent = server.unsent_len();
    assert!(
        (60_000..=64 * 1024 + 20_000).contains(&unsent),
        "about 64 KiB waits for the socket, not {unsent} bytes"
    );
    let held = server.buffered_capacity();
    assert!(
        held <= 2 * (64 * 1024 + 20_000),
        "the output buffer is at most twice what waits in it, not {held} bytes"
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_64_kib_handshake_message_fits_the_input_buffer() {
    // A ClientHello header that announces 65,535 bytes, sent in full-size
    // records. rustls joins it in the input buffer and only then finds it
    // malformed: the buffer limit must not end the connection first.
    let (server_io, mut client_io) = duplex(PIPE);
    let accept = tokio::spawn(LeanTlsStream::accept(server_io, server_config()));
    let mut message = vec![1, 0x00, 0xff, 0xff];
    message.resize(4 + 0xffff, 0);
    for fragment in message.chunks(16_384) {
        let len = u16::try_from(fragment.len()).unwrap().to_be_bytes();
        client_io
            .write_all(&[22, 3, 1, len[0], len[1]])
            .await
            .unwrap();
        client_io.write_all(fragment).await.unwrap();
    }
    let error = tokio::time::timeout(Duration::from_secs(5), accept)
        .await
        .unwrap()
        .unwrap()
        .err()
        .expect("the message is not a ClientHello");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        !error.to_string().contains("buffer limit"),
        "rustls, not the buffer limit, refused it: {error}"
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn after_both_close_notifies_each_want_gets_its_answer() {
    let (mut server, mut client) = connected().await;
    client.shutdown().await.unwrap();
    let mut buf = [0_u8; 8];
    assert_eq!(server.read(&mut buf).await.unwrap(), 0);
    server.shutdown().await.unwrap();
    // Both sides have sent close_notify, so rustls is in its Closed state.
    let mut read_buf = ReadBuf::new(&mut buf);
    assert_eq!(
        server.process(&mut Want::Read(&mut read_buf)).unwrap(),
        Progress::PeerClosed
    );
    assert_eq!(
        server.process(&mut Want::CloseNotify).unwrap(),
        Progress::Done
    );
    let late = server.process(&mut Want::Write(b"late")).unwrap_err();
    assert_eq!(late.kind(), std::io::ErrorKind::BrokenPipe);
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_full_read_leaves_later_records_encrypted() {
    let (mut server, mut client) = connected().await;
    for seed in 1..=3 {
        client.write_all(&pattern(100, seed)).await.unwrap();
        client.flush().await.unwrap();
    }
    let mut first = [0_u8; 100];
    server.read_exact(&mut first).await.unwrap();
    assert_eq!(first.to_vec(), pattern(100, 1));
    assert_eq!(
        server.plaintext.capacity(),
        0,
        "the records that the reader has no room for stay encrypted"
    );
    let mut rest = [0_u8; 200];
    server.read_exact(&mut rest).await.unwrap();
    assert_eq!(rest.get(..100).unwrap(), pattern(100, 2).as_slice());
    assert_eq!(rest.get(100..).unwrap(), pattern(100, 3).as_slice());
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn streamed_small_records_keep_the_input_buffer_at_one_read() {
    let (mut server, mut client) = connected().await;
    let sent: Vec<Vec<u8>> = (0..300_usize)
        .map(|index| pattern(1_000, u8::try_from(index % 250).unwrap()))
        .collect();
    let writer = async {
        for record in &sent {
            client.write_all(record).await.unwrap();
        }
        client.flush().await.unwrap();
    };
    let reader = async {
        let mut largest = 0;
        for record in &sent {
            let mut received = vec![0_u8; record.len()];
            server.read_exact(&mut received).await.unwrap();
            assert_eq!(&received, record);
            largest = largest.max(server.incoming.capacity());
        }
        largest
    };
    let ((), largest) = tokio::join!(writer, reader);
    // A record that ends past the buffer moves to its front; the buffer
    // grows only for a record larger than what it holds.
    assert!(
        largest <= READ_SIZE,
        "the input buffer grew to {largest} bytes for 1 KB records"
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_certificate_chain_larger_than_one_read_reaches_the_client() {
    // Copies of the root as extra chain certificates: the client does not
    // need them, and they make the Certificate record larger than the first
    // room the stream gives rustls.
    let root = CertificateDer::from_pem_file(fixture("cert.pem")).unwrap();
    let mut chain = vec![CertificateDer::from_pem_file(fixture("server-cert.pem")).unwrap()];
    chain.extend(std::iter::repeat_n(root, 6));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            chain,
            PrivateKeyDer::from_pem_file(fixture("server-key.pem")).unwrap(),
        )
        .unwrap();
    let (server_io, client_io) = duplex(PIPE);
    let (server, client) = tokio::join!(
        LeanTlsStream::accept(server_io, Arc::new(config)),
        TlsConnector::from(client_config(true))
            .connect(ServerName::try_from("localhost").unwrap(), client_io),
    );
    let (mut server, mut client) = (server.unwrap(), client.unwrap());
    server.write_all(b"chain").await.unwrap();
    server.flush().await.unwrap();
    let mut received = [0_u8; 5];
    client.read_exact(&mut received).await.unwrap();
    assert_eq!(&received, b"chain");
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_second_shutdown_sends_nothing_more() {
    let (mut server, mut client) = connected().await;
    server.shutdown().await.unwrap();
    // The socket's write side is shut, so a second close_notify would fail.
    server.shutdown().await.unwrap();
    let mut buf = [0_u8; 8];
    assert_eq!(client.read(&mut buf).await.unwrap(), 0);
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_read_that_drains_the_input_frees_it_at_once() {
    let (mut server, mut client) = connected().await;
    client.write_all(&pattern(100, 4)).await.unwrap();
    client.flush().await.unwrap();
    let mut received = [0_u8; 100];
    server.read_exact(&mut received).await.unwrap();
    assert_eq!(received.to_vec(), pattern(100, 4));
    // No read waits now: the stream must not wait for one to free the input.
    assert_eq!(server.buffered_capacity(), 0);
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_slow_reader_keeps_the_output_buffer_bounded() {
    let (server_io, client_io) = duplex(1_024);
    let (server, client) = tokio::join!(
        LeanTlsStream::accept(server_io, server_config()),
        TlsConnector::from(client_config(true))
            .connect(ServerName::try_from("localhost").unwrap(), client_io),
    );
    let (mut server, mut client) = (server.unwrap(), client.unwrap());
    // The writer keeps about 64 KiB waiting while the socket takes 1 KiB at
    // a time, so the output buffer never drains on its own.
    let total = 2 * 1024 * 1024;
    let writer = async {
        let mut largest = 0;
        let chunk = pattern(500, 6);
        let mut written = 0;
        while written < total {
            server.write_all(&chunk).await.unwrap();
            written += chunk.len();
            largest = largest.max(server.outgoing.capacity());
        }
        server.flush().await.unwrap();
        largest
    };
    let reader = async {
        let mut received = 0;
        let mut buf = vec![0_u8; 4_096];
        while received < total {
            let read = client.read(&mut buf).await.unwrap();
            assert!(read > 0, "the stream ended early");
            received += read;
        }
    };
    let (largest, ()) = tokio::join!(writer, reader);
    assert!(
        largest <= 4 * 64 * 1024,
        "the output buffer grew to {largest} bytes"
    );
    // Each byte moves to the front at most once for each byte sent before
    // it, so the copying stays linear in the bytes written. (The ciphertext
    // is a little larger than the data; copying for each write would move
    // about 64 KiB each time.)
    assert!(
        server.moved_output <= 2 * total,
        "the stream moved {} bytes to send {total}",
        server.moved_output
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn key_update_requests_while_the_server_only_reads_queue_nothing() {
    let (mut server, mut client) = connected().await;
    // rustls keeps one KeyUpdate answer until the server writes, so the
    // requests that come while it only reads add nothing to the output. The
    // data between them keeps rustls's limit on requests from ending the
    // connection.
    for round in 0..200_u16 {
        client.get_mut().1.refresh_traffic_keys().unwrap();
        let sent = pattern(10, u8::try_from(round % 250).unwrap());
        client.write_all(&sent).await.unwrap();
        client.flush().await.unwrap();
        let mut received = [0_u8; 10];
        server.read_exact(&mut received).await.unwrap();
        assert_eq!(received.to_vec(), sent);
        assert_eq!(server.unsent_len(), 0, "round {round}");
    }
    assert_eq!(server.buffered_capacity(), 0);
    // The one answer goes out ahead of the next data.
    server.write_all(b"after").await.unwrap();
    server.flush().await.unwrap();
    let mut echoed = [0_u8; 5];
    client.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"after");
}

/// The bytes that the switch to kernel TLS still reads for the record at the
/// front: the rest of its header, then the rest of its body (#2023).
#[cfg(all(feature = "tls-kernel", target_os = "linux"))]
#[test]
fn the_switch_counts_the_bytes_a_record_lacks() {
    use super::missing_record_bytes;
    assert_eq!(missing_record_bytes(&[]), 5);
    assert_eq!(missing_record_bytes(&[23, 3, 3]), 2);
    assert_eq!(missing_record_bytes(&[23, 3, 3, 0, 10]), 10);
    assert_eq!(missing_record_bytes(&[23, 3, 3, 0, 10, 1, 2, 3]), 7);
    assert_eq!(missing_record_bytes(&[23, 3, 3, 0, 2, 1, 2]), 0);
    assert_eq!(missing_record_bytes(&[23, 3, 3, 1, 0]), 256);
}

/// A rustls client driven by hand, so that a test controls where each TLS
/// byte goes.
#[cfg(all(feature = "tls-kernel", target_os = "linux"))]
async fn hand_driven_client(io: &mut DuplexStream) -> rustls::ClientConnection {
    let mut client = rustls::ClientConnection::new(
        client_config(true),
        ServerName::try_from("localhost").unwrap(),
    )
    .unwrap();
    loop {
        while client.wants_write() {
            let mut out = Vec::new();
            client.write_tls(&mut out).unwrap();
            io.write_all(&out).await.unwrap();
        }
        if !client.is_handshaking() {
            return client;
        }
        let mut buf = [0_u8; READ_SIZE];
        let read = io.read(&mut buf).await.unwrap();
        assert!(read > 0, "the server ended the handshake");
        client.read_tls(&mut &buf[..read]).unwrap();
        client.process_new_packets().unwrap();
    }
}

/// The client's TLS bytes for one write of `data`.
#[cfg(all(feature = "tls-kernel", target_os = "linux"))]
fn client_record(client: &mut rustls::ClientConnection, data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    client.writer().write_all(data).unwrap();
    let mut record = Vec::new();
    client.write_tls(&mut record).unwrap();
    record
}

/// The switch to kernel TLS must start the kernel at a record boundary: it
/// reads a record that came in part to its end, and not one byte further,
/// so the next record stays in the socket for the kernel (#2023).
#[cfg(all(feature = "tls-kernel", target_os = "linux"))]
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn the_switch_reads_exactly_to_the_end_of_a_record_that_came_in_part() {
    let (server_io, mut client_io) = duplex(PIPE);
    let accept = tokio::spawn(LeanTlsStream::accept(server_io, server_config()));
    let mut client = hand_driven_client(&mut client_io).await;
    let mut server = accept.await.unwrap().unwrap();

    // Inside the header, at its end, inside the body, and one byte short.
    for split in [1, 3, 5, usize::MAX] {
        // Fresh records each time: a record's sequence number is in its
        // encryption, so a repeated record would fail.
        let first = client_record(&mut client, b"hello");
        let second = client_record(&mut client, b"after");
        let split = split.min(first.len() - 1);
        client_io.write_all(&first[..split]).await.unwrap();
        // A lean read takes the part into user space and waits for the rest.
        // Bytes that only wait in the socket are the kernel's to read.
        {
            let mut buf = [0_u8; 16];
            let read = server.read(&mut buf);
            tokio::pin!(read);
            assert!(futures_util::poll!(read.as_mut()).is_pending());
        }
        assert_eq!(server.incoming_len - server.incoming_start, split);
        {
            let boundary = std::future::poll_fn(|cx| server.poll_record_boundary(cx));
            tokio::pin!(boundary);
            assert!(
                futures_util::poll!(boundary.as_mut()).is_pending(),
                "the switch waits for the rest of the record (split at {split})"
            );
            let mut rest = first[split..].to_vec();
            rest.extend_from_slice(&second);
            client_io.write_all(&rest).await.unwrap();
            assert!(boundary.await.unwrap(), "the record is whole");
        }
        assert_eq!(
            server.incoming_len, 0,
            "no byte after the record's end left the socket"
        );
        let mut hello = [0_u8; 5];
        server.read_exact(&mut hello).await.unwrap();
        assert_eq!(
            &hello, b"hello",
            "the decrypted record waits for the reader"
        );
        let mut after = [0_u8; 5];
        server.read_exact(&mut after).await.unwrap();
        assert_eq!(&after, b"after", "the next record was still in the socket");
    }
}

/// Records that came with the handshake are decrypted before the switch, so
/// their plaintext reaches the first reads (#2023).
#[cfg(all(feature = "tls-kernel", target_os = "linux"))]
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn the_switch_decrypts_whole_records_that_wait() {
    let (server_io, mut client_io) = duplex(PIPE);
    let accept = tokio::spawn(LeanTlsStream::accept(server_io, server_config()));
    let mut client = hand_driven_client(&mut client_io).await;
    let mut server = accept.await.unwrap().unwrap();

    let mut records = client_record(&mut client, b"one");
    records.extend(client_record(&mut client, b"two"));
    client_io.write_all(&records).await.unwrap();
    // Let rustls see the records: a lean read takes the first one.
    let mut one = [0_u8; 3];
    server.read_exact(&mut one).await.unwrap();
    assert_eq!(&one, b"one");
    assert!(std::future::poll_fn(|cx| server.poll_record_boundary(cx))
        .await
        .unwrap());
    assert_eq!(server.incoming_len, 0, "every whole record was decrypted");
    assert_eq!(&server.plaintext[server.plaintext_taken..], b"two");
}

/// A client that sent close_notify keeps its connection in user space.
#[cfg(all(feature = "tls-kernel", target_os = "linux"))]
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn a_closing_peer_stays_in_user_space() {
    let (server_io, mut client_io) = duplex(PIPE);
    let accept = tokio::spawn(LeanTlsStream::accept(server_io, server_config()));
    let mut client = hand_driven_client(&mut client_io).await;
    let mut server = accept.await.unwrap().unwrap();

    client.send_close_notify();
    let mut alert = Vec::new();
    client.write_tls(&mut alert).unwrap();
    client_io.write_all(&alert).await.unwrap();
    // The alert must be in rustls's view before the switch looks.
    let mut probe = [0_u8; 1];
    assert_eq!(server.read(&mut probe).await.unwrap(), 0);
    assert!(
        !std::future::poll_fn(|cx| server.poll_record_boundary(cx))
            .await
            .unwrap(),
        "a closing connection does not move"
    );
}
