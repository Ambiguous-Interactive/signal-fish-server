/// Both serve stacks must configure HTTP/2 RFC 8441 extended CONNECT:
/// the TLS ALPN list advertises `h2` (`security/tls.rs`), so a `wss://`
/// client negotiating HTTP/2 gets its WebSocket upgrade rejected unless
/// the TLS builder enables the CONNECT protocol — while the plain path
/// (`websocket/routes.rs`) already does. Source-pinned: the builders are
/// consumed inside the serve calls, and the behavior-level asymmetry only
/// reproduces with an h2-negotiating client plus TLS termination.
#[test]
fn both_serve_stacks_enable_http2_connect_protocol() {
    let main_source = include_str!("main.rs");
    let tls_block = main_source
        .split("Arm the pre-upgrade header-read deadline on the TLS path too")
        .nth(1)
        .expect("the TLS serve configuration block must exist");
    let tls_body = tls_block
        .split("\n        }")
        .next()
        .expect("TLS serve block delimited");
    assert!(
        tls_body.contains(".enable_connect_protocol()"),
        "the TLS serve stack must enable RFC 8441 extended CONNECT to match its h2 ALPN advertisement"
    );

    let routes_source = include_str!("websocket/routes.rs");
    assert!(
        routes_source.contains(".enable_connect_protocol()"),
        "the plain serve stack must keep RFC 8441 extended CONNECT enabled"
    );
}

/// Issue #553: both serve stacks must arm the HTTP/2 keep-alive cycle —
/// the only reaper for parked pre-upgrade h2 connections, since hyper's
/// `header_read_timeout` never applies to h2. Both stacks must also arm
/// the h2 builder's own timer: the http1 timer is not shared, and the
/// keep-alive ping sleep panics without it (observed as the Docker TLS
/// smoke failing its health check on the first 20 s ping tick).
/// Source-pinned: the reaping behavior on the plain path is covered by a
/// live-socket test (`parked_h2_connection_is_reaped_by_the_keep_alive_cycle`
/// in `websocket/routes.rs`), but the TLS builder inside `axum_server` is
/// only observable at this level.
#[test]
fn both_serve_stacks_arm_http2_keep_alive() {
    let main_source = include_str!("main.rs");
    let tls_block = main_source
        .split("Arm the pre-upgrade header-read deadline on the TLS path too")
        .nth(1)
        .expect("the TLS serve configuration block must exist");
    let tls_body = tls_block
        .split("\n        }")
        .next()
        .expect("TLS serve block delimited");
    assert!(
        tls_body.contains(".keep_alive_interval(Some(websocket::H2_KEEP_ALIVE_INTERVAL))"),
        "the TLS serve stack must arm the h2 keep-alive PING interval"
    );
    assert!(
        tls_body.contains(".keep_alive_timeout(websocket::H2_KEEP_ALIVE_TIMEOUT)"),
        "the TLS serve stack must arm the h2 keep-alive PING deadline"
    );
    assert_eq!(
        tls_body.matches(".timer(TokioTimer::new())").count(),
        2,
        "the TLS serve stack must arm a timer for http1 (header deadline) \
         AND for http2 (keep-alive pings)"
    );

    let routes_source = include_str!("websocket/routes.rs");
    let serve_fn = routes_source
        .split("pub async fn serve_with_http_header_deadline")
        .nth(1)
        .expect("serve_with_http_header_deadline must exist");
    let serve_body = serve_fn
        .split("\n}")
        .next()
        .expect("serve fn body delimited");
    assert!(
        serve_body.contains(".keep_alive_interval(Some(timeouts.h2_keep_alive_interval))"),
        "the plain serve stack must arm the h2 keep-alive PING interval"
    );
    assert!(
        serve_body.contains(".keep_alive_timeout(timeouts.h2_keep_alive_timeout)"),
        "the plain serve stack must arm the h2 keep-alive PING deadline"
    );
    assert_eq!(
        serve_body.matches(".timer(TokioTimer::new())").count(),
        2,
        "the plain serve stack must arm a timer for http1 (header deadline) \
         AND for http2 (keep-alive pings)"
    );
}
