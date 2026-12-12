//! End-to-end tests for the origin-header gate (#1975) over a real socket.

mod test_helpers;

use signal_fish_server::config::OriginGateConfig;
use signal_fish_server::security::origin_gate;
use signal_fish_server::websocket::create_router;
use std::time::Duration;
use test_helpers::{create_test_server, RunningTestServer};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::Error as WsError;

const DEADLINE: Duration = Duration::from_secs(10);
const CURRENT: &str = "current-origin-secret-0123456789";
const PREVIOUS: &str = "previous-origin-secret-012345678";

fn gate(enabled: bool, exempt_loopback: bool) -> OriginGateConfig {
    OriginGateConfig {
        enabled,
        secret: Some(CURRENT.to_owned()),
        previous_secret: Some(PREVIOUS.to_owned()),
        exempt_loopback,
        ..OriginGateConfig::default()
    }
}

async fn spawn(config: &OriginGateConfig) -> RunningTestServer {
    let server = create_test_server().await;
    let router = create_router("http://localhost:3000").with_state(server.clone());
    let router = origin_gate::apply(router, config).expect("the test gate builds");
    RunningTestServer::spawn(server, router).await
}

/// The HTTP status of a WebSocket upgrade: 101 when it upgrades.
async fn upgrade_status(running: &RunningTestServer, header: Option<&str>) -> StatusCode {
    let mut request = format!("ws://{}/ws", running.addr())
        .into_client_request()
        .expect("test request");
    if let Some(value) = header {
        request.headers_mut().insert(
            "x-signal-fish-origin",
            HeaderValue::from_str(value).expect("test header value"),
        );
    }
    match tokio::time::timeout(DEADLINE, tokio_tungstenite::connect_async(request))
        .await
        .expect("the upgrade answers before the deadline")
    {
        Ok((mut socket, response)) => {
            let _ = socket.close(None).await;
            response.status()
        }
        Err(WsError::Http(response)) => response.status(),
        Err(other) => panic!("unexpected upgrade error: {other}"),
    }
}

/// The HTTP status of `GET path`, sent over a plain TCP socket.
async fn get_status(running: &RunningTestServer, path: &str, header: Option<&str>) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(running.addr())
        .await
        .expect("connect to the test server");
    let extra = header.map_or_else(String::new, |value| {
        format!("x-signal-fish-origin: {value}\r\n")
    });
    let request = format!("GET {path} HTTP/1.1\r\nHost: test\r\n{extra}Connection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("send the request");
    let mut response = Vec::new();
    tokio::time::timeout(DEADLINE, stream.read_to_end(&mut response))
        .await
        .expect("the response arrives before the deadline")
        .expect("read the response");
    let response = String::from_utf8_lossy(&response);
    response
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or_else(|| panic!("no status line in {response:?}"))
}

#[tokio::test]
async fn without_the_gate_a_request_without_the_header_upgrades() {
    let running = spawn(&gate(false, false)).await;
    assert_eq!(
        upgrade_status(&running, None).await,
        StatusCode::SWITCHING_PROTOCOLS
    );
    running.shutdown().await;
}

#[tokio::test]
async fn with_the_gate_only_a_matching_header_upgrades() {
    let running = spawn(&gate(true, false)).await;
    assert_eq!(upgrade_status(&running, None).await, StatusCode::FORBIDDEN);
    assert_eq!(
        upgrade_status(&running, Some("wrong-origin-secret-0123456789ab")).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        upgrade_status(&running, Some(CURRENT)).await,
        StatusCode::SWITCHING_PROTOCOLS
    );
    assert_eq!(
        upgrade_status(&running, Some(PREVIOUS)).await,
        StatusCode::SWITCHING_PROTOCOLS
    );
    running.shutdown().await;
}

#[tokio::test]
async fn with_the_gate_every_http_route_needs_the_header() {
    let running = spawn(&gate(true, false)).await;
    for path in ["/health", "/client-config", "/no-such-path"] {
        assert_eq!(get_status(&running, path, None).await, 403, "{path}");
    }
    assert_eq!(get_status(&running, "/health", Some(CURRENT)).await, 200);
    running.shutdown().await;
}

#[tokio::test]
async fn an_exempt_loopback_peer_passes_without_the_header() {
    // The test server listens on 127.0.0.1, so every test client is a
    // loopback peer.
    let running = spawn(&gate(true, true)).await;
    assert_eq!(get_status(&running, "/health", None).await, 200);
    assert_eq!(
        upgrade_status(&running, None).await,
        StatusCode::SWITCHING_PROTOCOLS
    );
    running.shutdown().await;
}

#[tokio::test]
async fn allowed_paths_route_only_the_listed_paths() {
    let config = OriginGateConfig {
        allowed_paths: vec!["/ws".to_owned(), "/health".to_owned()],
        ..gate(true, false)
    };
    let running = spawn(&config).await;
    assert_eq!(get_status(&running, "/health", Some(CURRENT)).await, 200);
    assert_eq!(
        upgrade_status(&running, Some(CURRENT)).await,
        StatusCode::SWITCHING_PROTOCOLS
    );
    for path in ["/client-config", "/readyz", "/metrics", "/no-such-path"] {
        assert_eq!(
            get_status(&running, path, Some(CURRENT)).await,
            404,
            "{path}"
        );
    }
    // The header check still comes first.
    assert_eq!(get_status(&running, "/metrics", None).await, 403);
    running.shutdown().await;
}

#[tokio::test]
async fn an_exempt_loopback_peer_reaches_paths_outside_the_list() {
    let config = OriginGateConfig {
        allowed_paths: vec!["/ws".to_owned()],
        ..gate(true, true)
    };
    let running = spawn(&config).await;
    assert_eq!(get_status(&running, "/health", None).await, 200);
    running.shutdown().await;
}
