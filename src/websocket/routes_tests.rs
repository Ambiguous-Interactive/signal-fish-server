use super::*;

async fn hold_owner_forever<T>(_owner: T) {
    std::future::pending::<()>().await;
}

/// Minimal test server for probe-handler tests (same construction shape
/// as the binary's shutdown-drain tests).
async fn probe_test_server() -> Arc<EnhancedGameServer> {
    EnhancedGameServer::new(
        ServerConfig::default(),
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("failed to construct probe test server")
}
/// Readiness vs liveness contract (issue #521): `/readyz` flips to 503
/// the moment the drain commits, while `/health` stays liveness-only and
/// keeps answering 200 — an orchestrator probing readiness removes the
/// instance from rotation without mistaking a draining-but-gracefully-
/// closing process for a dead one. The verdict is `Cache-Control:
/// no-store` so no intermediary can serve a stale 200 across the flip.
#[tokio::test]
async fn readyz_flips_to_503_on_drain_while_health_stays_200() {
    let server = probe_test_server().await;

    let (headers, status) = readyz(State(server.clone())).await;
    assert_eq!(
        status,
        axum::http::StatusCode::OK,
        "a fresh server must report ready"
    );
    assert_eq!(
        headers[0].0,
        axum::http::header::CACHE_CONTROL,
        "the readiness verdict must carry cache headers"
    );
    assert_eq!(headers[0].1, "no-store");
    assert_eq!(
        health_check(State(server.clone()))
            .await
            .expect("health must be 200 while not draining"),
        "OK",
        "a fresh server must be live"
    );

    server.begin_shutdown_drain();

    let (_, status) = readyz(State(server.clone())).await;
    assert_eq!(
        status,
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "a draining server must report not-ready so deploy tooling stops routing"
    );
    assert!(
        health_check(State(server.clone())).await.is_ok(),
        "the drain must not change liveness: /health stays 200"
    );
}

#[tokio::test]
async fn serve_supervisor_propagates_cleanup_task_panics() {
    let (cleanup_shutdown_tx, _) = tokio::sync::watch::channel(false);
    let cleanup_task = tokio::spawn(async {
        panic!("injected cleanup failure");
    });

    let error = supervise_serve_and_cleanup(
        std::future::pending::<std::io::Result<()>>(),
        cleanup_shutdown_tx,
        cleanup_task,
    )
    .await
    .expect_err("cleanup panic must terminate the serving future");

    assert!(
        error.to_string().contains("server cleanup task failed")
            && error.to_string().contains("panicked"),
        "unexpected cleanup failure: {error}"
    );
}

#[tokio::test]
async fn serve_supervisor_signals_and_joins_cleanup_after_serve_returns() {
    let (cleanup_shutdown_tx, cleanup_shutdown_rx) = tokio::sync::watch::channel(false);
    let cleanup_task = tokio::spawn(wait_for_task_shutdown(cleanup_shutdown_rx));

    supervise_serve_and_cleanup(async { Ok(()) }, cleanup_shutdown_tx, cleanup_task)
        .await
        .expect("normal serve return should stop and join cleanup");
}

#[tokio::test]
async fn cancelling_polled_serve_supervisor_releases_cleanup_owner() {
    let owner = Arc::new(());
    let owner_weak = Arc::downgrade(&owner);
    let task_owner = Arc::clone(&owner);
    let cleanup_task = tokio::spawn(async move {
        hold_owner_forever(task_owner).await;
    });
    let (cleanup_shutdown_tx, _) = tokio::sync::watch::channel(false);
    let serve_polled = Arc::new(tokio::sync::Notify::new());
    let serve_polled_for_task = Arc::clone(&serve_polled);
    let supervisor = tokio::spawn(supervise_serve_and_cleanup(
        async move {
            serve_polled_for_task.notify_one();
            std::future::pending::<std::io::Result<()>>().await
        },
        cleanup_shutdown_tx,
        cleanup_task,
    ));
    serve_polled.notified().await;
    drop(owner);
    assert!(owner_weak.upgrade().is_some());

    supervisor.abort();
    let _ = supervisor.await;
    tokio::time::timeout(tokio::time::Duration::from_secs(1), async {
        while owner_weak.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelling the supervisor should abort cleanup and release its owner");
}

#[test]
fn fallible_router_constructors_return_invalid_origin_configuration() {
    for result in [
        try_create_router("https://game.example/path").map(|_| ()),
        try_create_standalone_router("https://game.example/path").map(|_| ()),
        try_websocket_route_v3("https://game.example/path").map(|_| ()),
    ] {
        let error = result.expect_err("invalid Origin configuration must be returned");
        assert!(
            error
                .to_string()
                .contains("not a canonical serialized browser origin"),
            "unexpected validation error: {error}"
        );
    }
}

#[tokio::test]
async fn run_server_rejects_invalid_origin_configuration_before_side_effects() {
    let error = run_server(
        "127.0.0.1:0".parse().expect("parse loopback address"),
        ServerConfig::default(),
        "https://game.example/path".to_string(),
    )
    .await
    .expect_err("invalid Origin configuration must stop server startup");

    assert!(
        error.to_string().contains("invalid security.cors_origins"),
        "unexpected startup error: {error}"
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn accepted_socket_preserves_listener_send_buffer_bound() {
    const REQUESTED_BYTES: u32 = 32 * 1_024;
    // Linux commonly reports exactly twice the request. macOS applies its
    // own accepted-socket rounding (for example, 65,328 for a 32-KiB
    // request). The cross-platform contract is the bounded kernel handoff,
    // not byte-for-byte equality with a pre-connect probe socket.
    const MAX_EFFECTIVE_BYTES: u32 = REQUESTED_BYTES * 2;

    let listener = bind_tcp_listener(
        "127.0.0.1:0".parse().expect("parse loopback address"),
        REQUESTED_BYTES,
    )
    .expect("bind bounded listener");
    let addr = listener.local_addr().expect("read listener address");
    let accept = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept loopback client");
        let stream = stream.into_std().expect("convert accepted stream");
        TcpSocket::from_std_stream(stream)
            .send_buffer_size()
            .expect("read accepted send buffer")
    });

    let client = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connect loopback client");
    let accepted = accept.await.expect("accept task panicked");
    drop(client);

    assert!(
        accepted <= MAX_EFFECTIVE_BYTES,
        "accepted socket SO_SNDBUF {accepted} exceeded the configured \
             two-times effective ceiling {MAX_EFFECTIVE_BYTES}"
    );
}

/// Regression: issue #197 — accepted WebSocket sockets must disable Nagle's
/// algorithm (`TCP_NODELAY`) so small bidirectional relay frames are not
/// stalled ~40-90 ms by the Nagle × delayed-ACK interaction on loopback.
///
/// Exercises the [`bind_serve_listener`] tap_io seam directly, so
/// deleting the nodelay wiring fails this test rather than shipping
/// silently. The header-deadline serve loop shares the same
/// [`configure_accepted_socket`] call, pinned by
/// [`serve_loop_configures_accepted_sockets_with_the_shared_helper`].
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn regression_197_accepted_socket_disables_nagle() {
    use axum::serve::Listener;

    let listener = bind_serve_listener("127.0.0.1:0".parse().expect("parse loopback address"), 0)
        .expect("bind listener");
    let addr = listener.local_addr().expect("read listener address");
    let accept = tokio::spawn(async move {
        let mut listener = listener;
        let (io, _) = listener.accept().await;
        io.nodelay().expect("read TCP_NODELAY on accepted socket")
    });

    let client = TcpStream::connect(addr)
        .await
        .expect("connect loopback client");
    let nodelay = accept.await.expect("accept task panicked");
    drop(client);

    assert!(
        nodelay,
        "accepted socket must have TCP_NODELAY enabled to avoid Nagle × \
             delayed-ACK relay stalls (issue #197)"
    );
}

/// Regression: issue #197 — the TLS serve path must disable Nagle on the raw
/// TCP stream before the handshake. Exercises [`ConfiguredAcceptor`], the
/// acceptor `main` installs on the `axum_server` TLS stack.
#[cfg(feature = "tls")]
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn regression_197_tls_acceptor_disables_nagle() {
    use axum_server::accept::Accept;

    let listener = bind_tcp_listener("127.0.0.1:0".parse().expect("parse loopback address"), 0)
        .expect("bind listener");
    let addr = listener.local_addr().expect("read listener address");
    let accept = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept loopback client");
        let (mut stream, ()) = ConfiguredAcceptor
            .accept(stream, ())
            .await
            .expect("configured acceptor");
        // The TLS path counts raw socket writes below TLS (issue #1923).
        let before = crate::websocket::ACCEPTED_SOCKET_IO.sample().writes;
        tokio::io::AsyncWriteExt::write_all(&mut stream, b"x")
            .await
            .expect("write through the counted stream");
        assert!(crate::websocket::ACCEPTED_SOCKET_IO.sample().writes > before);
        stream
            .get_ref()
            .nodelay()
            .expect("read TCP_NODELAY on accepted socket")
    });

    let client = TcpStream::connect(addr)
        .await
        .expect("connect loopback client");
    let nodelay = accept.await.expect("accept task panicked");
    drop(client);

    assert!(
        nodelay,
        "TLS ConfiguredAcceptor must enable TCP_NODELAY on the raw stream (issue #197)"
    );
}

/// The header-deadline serve loop must configure accepted sockets through
/// the same shared [`configure_accepted_socket`] helper the tap_io and TLS
/// seams use (issue #197 invariant). Source-pinned: the loop consumes the
/// stream inside its own task, so the behavior-level assertion lives in
/// the seam tests above.
#[test]
fn serve_loop_configures_accepted_sockets_with_the_shared_helper() {
    let source = include_str!("routes.rs");
    let serve_fn = source
        .split("pub async fn serve_with_http_header_deadline")
        .nth(1)
        .expect("serve_with_http_header_deadline must exist");
    let serve_body = serve_fn
        .split("\n}")
        .next()
        .expect("serve fn body delimited");
    assert!(
            serve_body.contains("configure_accepted_socket(&stream);"),
            "the header-deadline serve loop must call configure_accepted_socket on every              accepted stream so both plain paths share identical nodelay semantics"
        );
    assert!(
            serve_body.contains("try_join_next()"),
            "the serve loop must reap completed connection tasks; a JoinSet that only              joins at shutdown grows unboundedly with total connections served"
        );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore)]
async fn graceful_http_shutdown_preserves_an_active_response() {
    assert_http_drain_preserves_response(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore)]
async fn dropped_http_shutdown_sender_preserves_an_active_response() {
    assert_http_drain_preserves_response(true).await;
}

// Issue #843: polling the completed shutdown future again drops the request.
async fn assert_http_drain_preserves_response(drop_sender: bool) {
    use std::future::Future;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let router = axum::Router::new().route(
        "/held",
        axum::routing::get({
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            move || {
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                async move {
                    let wait = release.notified();
                    tokio::pin!(wait);
                    std::future::poll_fn(|cx| {
                        entered.notify_one();
                        wait.as_mut().poll(cx)
                    })
                    .await;
                    "finished"
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let serve_task = tokio::spawn(serve_with_http_header_deadline(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
        HttpServeTimeouts::production(Duration::from_secs(5)),
        shutdown_rx,
    ));
    let socket_io_before = crate::websocket::ACCEPTED_SOCKET_IO.sample();
    let request = b"GET /held HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(request).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("the real request must reach its held response");
    if drop_sender {
        drop(shutdown_tx);
    } else {
        shutdown_tx.send(true).unwrap();
    }
    // Keep the response pending across shutdown. A real-time observation
    // gives the socket task a chance to repoll the completed signal.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let completed_early = serve_task.is_finished();
    release.notify_one();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut response))
        .await
        .expect("shutdown must close the socket after the response")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), serve_task)
        .await
        .expect("the server must finish after its active request")
        .unwrap()
        .unwrap();
    assert!(!completed_early, "shutdown must retain the active request");
    assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(response.ends_with(b"finished"));
    // The plain path counts accepted-socket I/O (issue #1923). Other tests
    // share the process-wide counters, so only lower bounds hold.
    let socket_io = crate::websocket::ACCEPTED_SOCKET_IO.sample();
    assert!(socket_io.writes > socket_io_before.writes);
    assert!(socket_io.write_bytes - socket_io_before.write_bytes >= response.len() as u64);
    assert!(socket_io.reads > socket_io_before.reads);
    assert!(socket_io.read_bytes - socket_io_before.read_bytes >= request.len() as u64);
}

/// Issue #553: an HTTP/2 client that completes the connection preface and
/// then parks must be reaped by the keep-alive cycle. hyper applies no
/// header-read deadline to h2, so without keep-alive such a connection
/// holds its fd, task, and buffers forever. Behavior-level: the reaping
/// lives inside hyper, so only a real socket test observes it; short
/// injected keep-alive values keep the test fast and deterministic.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn parked_h2_connection_is_reaped_by_the_keep_alive_cycle() {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral test listener");
    let addr = listener.local_addr().expect("read test listener address");
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let serve_task = tokio::spawn(serve_with_http_header_deadline(
        listener,
        axum::Router::new().into_make_service_with_connect_info::<SocketAddr>(),
        HttpServeTimeouts {
            header_read_timeout: Duration::from_secs(60),
            h2_keep_alive_interval: Duration::from_millis(50),
            h2_keep_alive_timeout: Duration::from_millis(100),
        },
        shutdown_rx,
    ));

    let mut client = TcpStream::connect(addr)
        .await
        .expect("connect loopback client");
    // HTTP/2 connection preface (RFC 9113 section 3.4): the fixed octet
    // sequence followed by an empty SETTINGS frame.
    client
        .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .await
        .expect("write h2 preface");
    client
        .write_all(&[0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00])
        .await
        .expect("write empty SETTINGS frame");
    // Park without answering keep-alive PINGs: the server must close the
    // connection once the PING acknowledgement deadline passes.
    let mut drained = Vec::new();
    let reaped =
        tokio::time::timeout(Duration::from_secs(10), client.read_to_end(&mut drained)).await;
    assert!(
        reaped.is_ok(),
        "the parked h2 connection must be reaped by the keep-alive cycle"
    );
    // A keep-alive PING (type 0x6, 8-byte payload) must precede the close:
    // a connection task killed by a missing h2 timer would close after the
    // SETTINGS alone, with no PING on the wire (hyper panics when the ping
    // sleep is scheduled).
    assert!(
        drained
            .windows(4)
            .any(|window| window == [0x00, 0x00, 0x08, 0x06]),
        "the server must send a keep-alive PING before closing; no PING in \
             {} bytes means the connection died without keep-alive",
        drained.len()
    );

    shutdown_tx
        .send(true)
        .expect("serve shutdown signal accepted");
    serve_task
        .await
        .expect("serve task joined")
        .expect("serve task stopped cleanly");
}
