//! End-to-end tests for the optional security headers (#1994) over a real
//! socket, layered as `main.rs` layers them: outside the origin gate.

mod test_helpers;

use signal_fish_server::config::OriginGateConfig;
use signal_fish_server::security::{origin_gate, response_headers};
use signal_fish_server::websocket::create_router;
use std::time::Duration;
use test_helpers::{create_test_server, RunningTestServer};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderMap, HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::Error as WsError;

const DEADLINE: Duration = Duration::from_secs(10);
const SECRET: &str = "current-origin-secret-0123456789";

async fn spawn(security_headers: bool) -> RunningTestServer {
    let server = create_test_server().await;
    let gate = OriginGateConfig {
        enabled: true,
        secret: Some(SECRET.to_owned()),
        ..OriginGateConfig::default()
    };
    let router = create_router("http://localhost:3000").with_state(server.clone());
    let router = origin_gate::apply(router, &gate).expect("the test gate builds");
    let router = response_headers::apply(router, security_headers);
    RunningTestServer::spawn(server, router).await
}

/// The status and headers of a WebSocket upgrade to `/ws`.
async fn upgrade(running: &RunningTestServer, secret: Option<&str>) -> (StatusCode, HeaderMap) {
    let mut request = format!("ws://{}/ws", running.addr())
        .into_client_request()
        .expect("test request");
    if let Some(secret) = secret {
        request.headers_mut().insert(
            "x-signal-fish-origin",
            HeaderValue::from_str(secret).expect("test header value"),
        );
    }
    match tokio::time::timeout(DEADLINE, tokio_tungstenite::connect_async(request))
        .await
        .expect("the upgrade answers before the deadline")
    {
        Ok((mut socket, response)) => {
            let _ = socket.close(None).await;
            (response.status(), response.headers().clone())
        }
        Err(WsError::Http(response)) => (response.status(), response.headers().clone()),
        Err(other) => panic!("unexpected upgrade error: {other}"),
    }
}

/// The raw response head of `GET /health` with the gate secret.
async fn health_head(running: &RunningTestServer) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(running.addr())
        .await
        .expect("connect to the test server");
    let request = format!(
        "GET /health HTTP/1.1\r\nHost: test\r\nx-signal-fish-origin: {SECRET}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("send the request");
    let mut response = Vec::new();
    tokio::time::timeout(DEADLINE, stream.read_to_end(&mut response))
        .await
        .expect("the response arrives before the deadline")
        .expect("read the response");
    let response = String::from_utf8_lossy(&response).to_ascii_lowercase();
    response
        .split("\r\n\r\n")
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn assert_all_headers(headers: &HeaderMap, what: &str) {
    for (name, value) in response_headers::SECURITY_HEADERS {
        assert_eq!(
            headers.get(name.as_str()).map(HeaderValue::as_bytes),
            Some(value.as_bytes()),
            "{what}: {name}"
        );
    }
}

#[tokio::test]
async fn every_response_carries_the_headers_when_enabled() {
    let running = spawn(true).await;
    let (status, headers) = upgrade(&running, Some(SECRET)).await;
    assert_eq!(status, StatusCode::SWITCHING_PROTOCOLS);
    assert_all_headers(&headers, "the 101 upgrade");
    let (status, headers) = upgrade(&running, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_all_headers(&headers, "the gate's 403");
    let head = health_head(&running).await;
    assert!(head.starts_with("http/1.1 200"), "{head}");
    for (name, value) in response_headers::SECURITY_HEADERS {
        let line = format!("{}: {}", name.as_str(), value.to_ascii_lowercase());
        assert!(head.contains(&line), "/health lacks {line:?}: {head}");
    }
    running.shutdown().await;
}

#[tokio::test]
async fn no_response_carries_the_headers_when_disabled() {
    let running = spawn(false).await;
    for secret in [Some(SECRET), None] {
        let (_, headers) = upgrade(&running, secret).await;
        for (name, _) in response_headers::SECURITY_HEADERS {
            assert!(headers.get(name.as_str()).is_none(), "{secret:?}: {name}");
        }
    }
    running.shutdown().await;
}
