//! TLS deployment boundary regressions over the real binary (issue #740,
//! ledger ARM-C035 / ARM-C036).
//!
//! - The shutdown drain choreography (v3 `GoingAway` advisory, coded
//!   `4000 server_shutdown` close, bounded process exit) is pinned over plain
//!   sockets in `close_code_semantics_e2e.rs`. Here the same contract is
//!   pinned over `wss://` against the real TLS server process.
//! - A fallible startup step must abort with a non-zero exit, no
//!   "Server started" announcement, and no listener. The invariant holds by
//!   construction (every fallible step precedes the bind and the start logs
//!   follow it); these regressions pin it.
//!
//! Unix-only: the drain trigger is SIGTERM, and the bind-conflict outcome
//! rests on Unix bind semantics (the server listener sets `SO_REUSEADDR`,
//! which on Windows can bind over a blocker without `SO_EXCLUSIVEADDRUSE`).
//! Windows CI keeps the plain-socket drain and startup pins.

#![cfg(all(feature = "tls", unix))]

mod test_helpers;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use hyper_util::rt::TokioIo;
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::{pem::PemObject, CertificateDer, ServerName};
use serde_json::{json, Value};
use signal_fish_server::protocol::{ClientMessage, ServerMessage};
use tokio::net::TcpStream;
use tokio_rustls::{client::TlsStream, TlsConnector};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

const CONNECT_DEADLINE: Duration = Duration::from_secs(30);
/// Ceiling on every single-frame wait inside the drain test; the bounds under
/// test (1 s grace, 5 s settle) are far below it.
const FRAME_DEADLINE: Duration = Duration::from_secs(15);
/// Ceiling from SIGTERM to process exit: 1 s grace + 5 s settle + TLS
/// shutdown, with runner slack. A default-grace drain (30 s) times this out.
const EXIT_BOUND: Duration = Duration::from_secs(20);
/// Ceiling on a startup-failure run: the binary must abort promptly, not hang.
const FAILURE_EXIT_BOUND: Duration = Duration::from_secs(30);

type TestSocket = WebSocketStream<TlsStream<TcpStream>>;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/tls")
        .join(name)
}

fn reserve_port() -> u16 {
    let listener = std::net::TcpListener::bind(("0.0.0.0", 0)).expect("bind port probe");
    listener.local_addr().expect("read port probe").port()
}

/// A spawned server process bound to its workdir. The config, logs, and any
/// PEM material live in one temp directory that dies with the struct.
struct SpawnedServer {
    child: tokio::process::Child,
    port: u16,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    _workdir: tempfile::TempDir,
}

impl SpawnedServer {
    fn stdout(&self) -> String {
        std::fs::read_to_string(&self.stdout_path).unwrap_or_default()
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    fn send_sigterm(&self) {
        self.send_signal("TERM");
    }

    fn send_signal(&self, signal: &str) {
        // Tokio exposes only SIGKILL. Use the system command for others.
        let pid = self.child.id().expect("server child pid");
        let delivered = std::process::Command::new("kill")
            .args([&format!("-{signal}"), &pid.to_string()])
            .status()
            .expect("run kill");
        assert!(delivered.success(), "deliver SIG{signal} to the server");
    }

    /// Poll the logs until `needle` appears, or panic after `bound`.
    async fn wait_for_log(&self, needle: &str, bound: Duration) {
        let deadline = tokio::time::Instant::now() + bound;
        while !self.stdout().contains(needle) && !self.stderr().contains(needle) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "log line {needle:?} did not appear within {bound:?}\nstdout:\n{}\nstderr:\n{}",
                self.stdout(),
                self.stderr()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Poll until the process exits or `bound` elapses.
    async fn wait_for_exit(&mut self, bound: Duration) -> std::process::ExitStatus {
        let deadline = tokio::time::Instant::now() + bound;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll server process") {
                return status;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "server process did not exit within {bound:?}\nstdout:\n{}\nstderr:\n{}",
                self.stdout(),
                self.stderr()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

impl Drop for SpawnedServer {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        if std::thread::panicking() {
            eprintln!(
                "server stdout:\n{}\nserver stderr:\n{}",
                self.stdout(),
                self.stderr()
            );
        }
    }
}

/// Spawn the real binary with the given config JSON in a fresh workdir.
fn spawn_server(config: Value) -> SpawnedServer {
    let port = config
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
        .expect("config carries a valid port");
    let workdir = tempfile::tempdir().expect("create server workdir");
    let config_path = workdir.path().join("config.json");
    let stdout_path = workdir.path().join("server.stdout.log");
    let stderr_path = workdir.path().join("server.stderr.log");
    std::fs::write(
        &config_path,
        serde_json::to_vec_pretty(&config).expect("serialize server config"),
    )
    .expect("write server config");

    let stdout_file = std::fs::File::create(&stdout_path).expect("create server stdout log");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create server stderr log");
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_signal-fish-server"));
    command
        .current_dir(workdir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .kill_on_drop(true);
    // Inherited SIGNAL_FISH* variables (config path, env overrides) must not
    // leak into the spawned server's configuration.
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(|key| key.starts_with("SIGNAL_FISH"))
        {
            command.env_remove(key);
        }
    }
    command.env("SIGNAL_FISH_CONFIG_PATH", &config_path);
    let child = command.spawn().expect("spawn server binary");
    SpawnedServer {
        child,
        port,
        stdout_path,
        stderr_path,
        _workdir: workdir,
    }
}

fn tls_server_config(certificate: &Path, private_key: &Path) -> Value {
    json!({
        "port": reserve_port(),
        "server": { "drain_grace_secs": 1 },
        "security": {
            "enforce_app_id_allowlist": false,
            "require_metrics_auth": false,
            "cors_origins": "*",
            "transport": {
                "tls": {
                    "enabled": true,
                    "certificate_path": certificate,
                    "private_key_path": private_key
                }
            }
        },
        "logging": { "enable_file_logging": false }
    })
}

fn plain_server_config(port: u16) -> Value {
    json!({
        "port": port,
        "security": {
            "enforce_app_id_allowlist": false,
            "require_metrics_auth": false,
            "cors_origins": "*"
        },
        "logging": { "enable_file_logging": false }
    })
}

fn client_config() -> Arc<ClientConfig> {
    let server_certificate =
        CertificateDer::from_pem_file(fixture("cert.pem")).expect("parse server certificate");
    let mut roots = RootCertStore::empty();
    roots
        .add(server_certificate)
        .expect("trust test server certificate");
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("configure client TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
}

async fn tls_ready(port: u16) -> bool {
    let ready = async {
        let tcp = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
        TlsConnector::from(client_config())
            .connect(ServerName::try_from("localhost").ok()?, tcp)
            .await
            .ok()
    };
    tokio::time::timeout(Duration::from_secs(2), ready)
        .await
        .ok()
        .flatten()
        .is_some()
}

/// Spawn the TLS server and wait until its listener answers a TLS handshake.
/// Each attempt gets a fresh port: the probed port can be stolen between the
/// probe bind and the server bind on a loaded runner.
async fn spawn_ready_tls_server(make_config: impl Fn() -> Value) -> SpawnedServer {
    let mut failures = Vec::new();
    for attempt in 1..=5 {
        let mut server = spawn_server(make_config());
        let deadline = tokio::time::Instant::now() + CONNECT_DEADLINE;
        loop {
            if let Some(status) = server.child.try_wait().expect("poll TLS server") {
                failures.push(format!(
                    "attempt {attempt} on port {} exited {status}\nstdout:\n{}\nstderr:\n{}",
                    server.port,
                    server.stdout(),
                    server.stderr()
                ));
                break;
            }
            if tls_ready(server.port).await {
                return server;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "attempt {attempt}: TLS server did not bind within {CONNECT_DEADLINE:?}\
                 \nstdout:\n{}\nstderr:\n{}",
                server.stdout(),
                server.stderr()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    panic!(
        "TLS server did not bind after 5 fresh-port attempts:\n{}",
        failures.join("\n\n")
    );
}

async fn spawn_ready_plain_server(config: Value) -> SpawnedServer {
    let server = spawn_server(config);
    tokio::time::timeout(CONNECT_DEADLINE, async {
        while TcpStream::connect(("127.0.0.1", server.port))
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("plain listener readiness");
    server
}

async fn connect_tls(port: u16, config: Arc<ClientConfig>) -> TlsStream<TcpStream> {
    let tcp = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect TLS socket");
    TlsConnector::from(config)
        .connect(
            ServerName::try_from("localhost").expect("valid test server name"),
            tcp,
        )
        .await
        .expect("complete TLS handshake")
}

async fn connect_h2_tls(port: u16) -> TlsStream<TcpStream> {
    let mut config = (*client_config()).clone();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let tls = connect_tls(port, Arc::new(config)).await;
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
    tls
}

async fn connect_wss(port: u16) -> TestSocket {
    let tls = connect_tls(port, client_config()).await;
    let request = format!("wss://localhost:{port}/v2/ws")
        .into_client_request()
        .expect("build WebSocket request");
    let (socket, _) = tokio_tungstenite::client_async(request, tls)
        .await
        .expect("WebSocket upgrade over TLS");
    socket
}

/// Next server protocol message, skipping non-text control frames.
async fn next_server_message<S>(socket: &mut WebSocketStream<S>) -> ServerMessage
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        let frame = tokio::time::timeout(FRAME_DEADLINE, socket.next())
            .await
            .expect("timed out waiting for a server frame")
            .expect("connection closed while waiting for a server frame")
            .expect("transport error while waiting for a server frame");
        let Message::Text(text) = frame else {
            continue;
        };
        break serde_json::from_str(&text).expect("valid ServerMessage");
    }
}

/// Drain frames until the server's close frame arrives; return the observed
/// `(code, reason)`. A bare termination is exactly the anti-pattern this
/// suite exists to forbid.
async fn read_close_frame<S>(socket: &mut WebSocketStream<S>, context: &str) -> (u16, String)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        let frame = tokio::time::timeout(FRAME_DEADLINE, socket.next())
            .await
            .unwrap_or_else(|_| panic!("{context}: timed out waiting for the close frame"))
            .unwrap_or_else(|| panic!("{context}: stream ended with no close frame at all"))
            .unwrap_or_else(|error| {
                panic!("{context}: transport error instead of a semantic close: {error}")
            });
        match frame {
            Message::Close(Some(close)) => {
                return (u16::from(close.code), close.reason.to_string());
            }
            Message::Close(None) => panic!("{context}: server closed with NO close code"),
            _ => continue,
        }
    }
}

/// Drain frames until the v3 `GoingAway` advisory arrives. Unrelated
/// application traffic (pings, relay stats) may interleave; a close before
/// the advisory is a contract violation.
async fn read_going_away<S>(socket: &mut WebSocketStream<S>) -> (u64, Option<u64>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        let frame = tokio::time::timeout(FRAME_DEADLINE, socket.next())
            .await
            .expect("timed out waiting for GoingAway")
            .expect("connection closed before GoingAway")
            .expect("transport error while waiting for GoingAway");
        let Message::Text(text) = frame else {
            continue;
        };
        if let Ok(ServerMessage::GoingAway {
            deadline_ms,
            retry_after_secs,
        }) = serde_json::from_str(&text)
        {
            return (deadline_ms, retry_after_secs);
        }
    }
}

async fn authenticate_v3<S>(socket: &mut WebSocketStream<S>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let auth = ClientMessage::Authenticate {
        app_id: "tls-drain-test".to_string(),
        connect_token: None,
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: Some(3),
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        game_data_codecs: None,
    };
    socket
        .send(Message::Text(
            serde_json::to_string(&auth)
                .expect("serialize Authenticate")
                .into(),
        ))
        .await
        .expect("send Authenticate");
    let reply = next_server_message(socket).await;
    assert!(
        matches!(reply, ServerMessage::Authenticated { .. }),
        "authenticate must succeed over wss: {reply:?}"
    );
}

async fn join_room<S>(socket: &mut WebSocketStream<S>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let join = ClientMessage::JoinRoom {
        game_name: "tls-drain-game".to_string(),
        room_code: Some("TLSDRN".to_string()),
        player_name: "drain-peer".to_string(),
        max_players: Some(4),
        supports_authority: Some(false),
        relay_transport: None,
        password: None,
        join_only: None,
    };
    socket
        .send(Message::Text(
            serde_json::to_string(&join)
                .expect("serialize JoinRoom")
                .into(),
        ))
        .await
        .expect("send JoinRoom");
    loop {
        match next_server_message(socket).await {
            ServerMessage::RoomJoined(_) => return,
            ServerMessage::RoomJoinFailed { reason, .. } => {
                panic!("join failed over wss: {reason}")
            }
            _ => continue,
        }
    }
}

/// The drain choreography holds identically over TLS (ARM-C035): a seated v3
/// client receives the `GoingAway` advisory, then the coded
/// `4000 server_shutdown` close, and the process exits cleanly within the
/// bounded drain budget.
#[tokio::test]
async fn shutdown_drain_over_tls_advises_then_closes_4000_and_exits_bounded() {
    let mut server = spawn_ready_tls_server(|| {
        tls_server_config(&fixture("server-cert.pem"), &fixture("server-key.pem"))
    })
    .await;

    let mut socket = connect_wss(server.port).await;
    authenticate_v3(&mut socket).await;
    join_room(&mut socket).await;

    let sigterm_unix_ms = unix_epoch_ms_now();
    server.send_sigterm();

    // 1. The best-effort v3 advisory arrives first, anchored at the drain.
    let (deadline_ms, retry_after_secs) = read_going_away(&mut socket).await;
    assert!(
        deadline_ms > sigterm_unix_ms,
        "the GoingAway deadline must be anchored after the drain signal \
         (signal at {sigterm_unix_ms}, deadline {deadline_ms})"
    );
    assert!(
        deadline_ms.saturating_sub(sigterm_unix_ms) < 15_000,
        "the GoingAway deadline must track the 1 s test grace, not a \
         default (signal at {sigterm_unix_ms}, deadline {deadline_ms})"
    );
    assert_eq!(
        retry_after_secs,
        Some(1),
        "retry_after must mirror the configured 1 s drain grace"
    );

    // 2. The authoritative signal: the coded close itself.
    let (code, reason) = read_close_frame(&mut socket, "TLS shutdown drain").await;
    assert_eq!(code, 4000, "shutdown must close with 4000 ({reason})");
    assert_eq!(reason, "server_shutdown");
    drop(socket);

    // 3. The process must exit cleanly within the bounded budget.
    let status = server.wait_for_exit(EXIT_BOUND).await;
    assert!(
        status.success(),
        "a completed drain must exit cleanly (status {status})"
    );
}

/// The certificate that a new TLS handshake on `port` presents.
async fn served_certificate(port: u16) -> CertificateDer<'static> {
    let tls = connect_tls(port, client_config()).await;
    tls.get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first())
        .expect("the server presents a certificate")
        .clone()
        .into_owned()
}

/// SIGHUP reads the certificate and key again (#1975): new handshakes get
/// the renewed certificate, an open WebSocket stays up, and a failed reload
/// keeps the running certificate.
#[tokio::test]
async fn sighup_reloads_the_tls_certificate_and_keeps_open_connections() {
    let certs = tempfile::tempdir().expect("create certificate directory");
    let cert_path = certs.path().join("fullchain.pem");
    let key_path = certs.path().join("privkey.pem");
    std::fs::copy(fixture("server-cert.pem"), &cert_path).expect("copy certificate");
    std::fs::copy(fixture("server-key.pem"), &key_path).expect("copy private key");
    let original =
        CertificateDer::from_pem_file(fixture("server-cert.pem")).expect("parse certificate");
    let renewed = CertificateDer::from_pem_file(fixture("server-renewed-cert.pem"))
        .expect("parse renewed certificate");
    assert_ne!(original, renewed);

    let server = spawn_ready_tls_server(|| tls_server_config(&cert_path, &key_path)).await;
    assert_eq!(served_certificate(server.port).await, original);
    let mut socket = connect_wss(server.port).await;
    authenticate_v3(&mut socket).await;

    // Renew in place, as an ACME client does. Without a signal, the server
    // keeps the certificate that it loaded at startup.
    std::fs::copy(fixture("server-renewed-cert.pem"), &cert_path).expect("renew certificate");
    std::fs::copy(fixture("server-renewed-key.pem"), &key_path).expect("renew private key");
    assert_eq!(served_certificate(server.port).await, original);

    server.send_signal("HUP");
    server
        .wait_for_log("TLS certificate and key reloaded", CONNECT_DEADLINE)
        .await;
    assert_eq!(served_certificate(server.port).await, renewed);
    // The connection opened before the reload still works.
    join_room(&mut socket).await;

    // A broken file fails the reload, and the running certificate stays.
    std::fs::write(&cert_path, b"not a certificate").expect("corrupt certificate");
    server.send_signal("HUP");
    server
        .wait_for_log("TLS certificate reload failed", CONNECT_DEADLINE)
        .await;
    assert_eq!(served_certificate(server.port).await, renewed);
    drop(socket);
}

#[tokio::test]
async fn tls_listener_refuses_tcp_during_websocket_grace() {
    const GRACE: Duration = Duration::from_secs(6);
    let config = || {
        let mut config = tls_server_config(&fixture("server-cert.pem"), &fixture("server-key.pem"));
        config["server"]["drain_grace_secs"] = json!(GRACE.as_secs());
        config
    };
    let mut server = spawn_ready_tls_server(config).await;
    let port = server.port;
    let (mut h2, driver) = tokio::time::timeout(CONNECT_DEADLINE, async {
        test_helpers::open_h2(connect_h2_tls(port).await).await
    })
    .await
    .expect("connect TLS HTTP/2");
    let request = hyper::Request::builder()
        .method(hyper::Method::CONNECT)
        .uri(format!("https://localhost:{port}/v3/ws"))
        .header("sec-websocket-version", "13")
        .extension(hyper::ext::Protocol::from_static("websocket"))
        .body(axum::body::Body::empty())
        .expect("extended CONNECT request");
    let response = tokio::time::timeout(FRAME_DEADLINE, h2.send_request(request))
        .await
        .expect("extended CONNECT response deadline")
        .expect("extended CONNECT response");
    assert_eq!(response.status(), hyper::StatusCode::OK);
    let upgraded = hyper::upgrade::on(response).await.expect("h2 upgrade");
    let mut socket = WebSocketStream::from_raw_socket(
        TokioIo::new(upgraded),
        tokio_tungstenite::tungstenite::protocol::Role::Client,
        None,
    )
    .await;
    authenticate_v3(&mut socket).await;
    join_room(&mut socket).await;

    let shutdown_started = tokio::time::Instant::now();
    server.send_sigterm();
    let (_, retry_after_secs) = read_going_away(&mut socket).await;
    assert_eq!(retry_after_secs, Some(GRACE.as_secs()));

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match TcpStream::connect(("127.0.0.1", port)).await {
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => break,
                // A dial already in flight when the listener closes can
                // reset. Require a later refusal to prove that it closed.
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                Err(error) => panic!("expected TCP refusal during grace, got {error}"),
                Ok(_) => {}
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("fresh TCP connections still succeed during WebSocket grace");

    let ping = b"during grace".as_slice();
    socket
        .send(Message::Ping(ping.to_vec().into()))
        .await
        .expect("send Ping during grace");
    let pong = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Pong(payload))) => break payload,
                Some(Ok(Message::Close(close))) => panic!("socket closed during grace: {close:?}"),
                Some(Ok(_)) => continue,
                other => panic!("socket lost during grace: {other:?}"),
            }
        }
    })
    .await
    .expect("receive Pong during grace");
    assert_eq!(pong.as_ref(), ping);
    assert_eq!(
        read_close_frame(&mut socket, "TLS listener drain").await,
        (4000, "server_shutdown".to_string())
    );
    assert!(shutdown_started.elapsed() >= GRACE, "full WebSocket grace");
    socket.flush().await.expect("flush coded close response");
    drop(socket);
    assert!(server.wait_for_exit(EXIT_BOUND).await.success());
    drop(driver);

    let mut replacement = spawn_ready_tls_server(|| {
        let mut config = config();
        config["port"] = json!(port);
        config
    })
    .await;
    let mut socket = connect_wss(replacement.port).await;
    authenticate_v3(&mut socket).await;
    socket.close(None).await.expect("close replacement client");
    replacement.send_sigterm();
    assert!(replacement.wait_for_exit(EXIT_BOUND).await.success());
}

/// A bind conflict aborts with a non-zero exit and no "Server started"
/// announcement (ARM-C036): a server that lost the bind must never announce
/// a successful start.
#[tokio::test]
async fn port_bind_conflict_exits_nonzero_without_start_announcement() {
    let port = reserve_port();
    // Occupy the SAME wildcard address the server binds (`0.0.0.0`, with
    // `SO_REUSEADDR`): wildcard-vs-specific overlap rules differ across Unix
    // variants, while a plain wildcard listener conflicts with it everywhere.
    let blocker = std::net::TcpListener::bind(("0.0.0.0", port)).expect("occupy the port");
    let mut server = spawn_server(plain_server_config(port));

    let status = server.wait_for_exit(FAILURE_EXIT_BOUND).await;
    assert!(
        !status.success(),
        "a bind conflict must abort the process with a non-zero exit"
    );
    let combined = format!("{}{}", server.stdout(), server.stderr());
    assert!(
        combined.contains("Address already in use"),
        "the abort must be attributed to the occupied port:\n{combined}"
    );
    assert!(
        !combined.contains("Server started"),
        "a server that failed to bind must not announce a successful start:\n{combined}"
    );
    drop(blocker);
}

/// TLS material that fails to parse aborts before the bind (ARM-C036): the
/// process exits non-zero, never announces a start, and leaves no listener
/// reachable on the port.
#[tokio::test]
async fn invalid_tls_pem_exits_nonzero_without_announcement_or_listener() {
    let workdir = tempfile::tempdir().expect("create workdir");
    let bad_cert = workdir.path().join("bad-cert.pem");
    let bad_key = workdir.path().join("bad-key.pem");
    std::fs::write(&bad_cert, "this is not a PEM certificate\n").expect("write bad cert");
    std::fs::write(&bad_key, "this is not a PEM key\n").expect("write bad key");

    let mut server = spawn_server(tls_server_config(&bad_cert, &bad_key));

    let status = server.wait_for_exit(FAILURE_EXIT_BOUND).await;
    assert!(
        !status.success(),
        "invalid TLS material must abort the process with a non-zero exit"
    );
    let combined = format!("{}{}", server.stdout(), server.stderr());
    assert!(
        !combined.contains("Server started"),
        "a server whose TLS material failed must not announce a successful start:\n{combined}"
    );
    assert!(
        combined.contains("failed to initialize TLS configuration"),
        "the abort must be attributed to the TLS material:\n{combined}"
    );

    // No half-started server stays reachable on the port.
    let probe = TcpStream::connect(("127.0.0.1", server.port)).await;
    assert!(
        probe.is_err(),
        "a server aborted before bind must leave no listener on its port"
    );
}

/// Issue #845: RFC 8441 uses CONNECT, while HTTP/1 upgrades use GET.
/// Exercise the production router and both listener stacks through real h2 DATA frames.
#[tokio::test]
async fn http2_extended_connect_authenticates_on_plain_binary_aliases() {
    authenticate_binary_aliases(false).await;
}

#[tokio::test]
async fn http2_extended_connect_authenticates_on_tls_binary_aliases() {
    authenticate_binary_aliases(true).await;
}

async fn authenticate_binary_aliases(tls: bool) {
    let server = if tls {
        spawn_ready_tls_server(|| {
            tls_server_config(&fixture("server-cert.pem"), &fixture("server-key.pem"))
        })
        .await
    } else {
        spawn_ready_plain_server(plain_server_config(reserve_port())).await
    };
    for path in ["/v2/ws", "/v3/ws"] {
        if tls {
            let stream = connect_h2_tls(server.port).await;
            test_helpers::authenticate_over_h2(stream, server.port, path, "https").await;
        } else {
            let tcp = TcpStream::connect(("127.0.0.1", server.port))
                .await
                .expect("connect h2 socket");
            test_helpers::authenticate_over_h2(tcp, server.port, path, "http").await;
        }
    }
}

/// Required token binding must not become optional when CONNECT reaches the handler.
#[tokio::test]
async fn http2_extended_connect_rejects_missing_required_token_binding() {
    let server = spawn_ready_tls_server(|| {
        let mut config = tls_server_config(&fixture("server-cert.pem"), &fixture("server-key.pem"));
        config["security"]["transport"]["token_binding"] =
            json!({ "enabled": true, "required": true });
        config
    })
    .await;
    tokio::time::timeout(FRAME_DEADLINE, async {
        let tcp = TcpStream::connect(("127.0.0.1", server.port))
            .await
            .unwrap();
        let mut config = (*client_config()).clone();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let stream = TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let (mut sender, mut driver) = test_helpers::open_h2(stream).await;
        for path in ["/v2/ws", "/v3/ws"] {
            let request = hyper::Request::builder()
                .method(hyper::Method::CONNECT)
                .uri(format!("https://localhost:{}{path}", server.port))
                .header("sec-websocket-version", "13")
                .extension(hyper::ext::Protocol::from_static("websocket"))
                .body(axum::body::Body::empty())
                .unwrap();
            let response = sender
                .send_request(request)
                .await
                .expect("binding rejection");
            assert_eq!(response.status(), hyper::StatusCode::BAD_REQUEST, "{path}");
            let body = axum::body::to_bytes(axum::body::Body::new(response.into_body()), 1024)
                .await
                .unwrap();
            assert_eq!(
                body.as_ref(),
                b"token binding subprotocol required",
                "{path}"
            );
        }
        driver.abort_all();
        while driver.join_next().await.is_some() {}
    })
    .await
    .expect("required binding rejection deadline");
}

/// `server.core_runtimes`: one runtime and one listener for each CPU (#2127).
#[cfg(all(feature = "core-runtimes", target_os = "linux"))]
mod core_runtimes {
    use super::*;

    fn on_core_runtimes(mut config: Value) -> Value {
        config["server"]["core_runtimes"] = json!(true);
        config["server"]["drain_grace_secs"] = json!(1);
        config["security"]["max_connections_per_ip"] = json!(10_000);
        config
    }

    fn cpus() -> usize {
        std::thread::available_parallelism()
            .expect("count the CPUs")
            .get()
    }

    /// How many of the server's threads run a core's runtime.
    fn core_threads(server: &SpawnedServer) -> usize {
        let pid = server.child.id().expect("server child pid");
        std::fs::read_dir(format!("/proc/{pid}/task"))
            .expect("list the server's threads")
            .filter_map(|thread| std::fs::read_to_string(thread.ok()?.path().join("comm")).ok())
            .filter(|name| name.starts_with("sf-core-"))
            .count()
    }

    /// How many sockets listen on the port.
    fn listeners(port: u16) -> usize {
        const LISTEN: &str = "0A";
        let port = format!(":{port:04X}");
        std::fs::read_to_string("/proc/net/tcp")
            .expect("list the TCP sockets")
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>())
            .filter(|fields| fields[1].ends_with(&port) && fields[3] == LISTEN)
            .count()
    }

    /// Every connection, on whichever core, gets the drain's coded close, and
    /// the process then ends in time.
    async fn drain_closes_every_core<S>(
        mut server: SpawnedServer,
        connect: impl AsyncFn(u16) -> WebSocketStream<S>,
    ) where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        // The port accepts connections before the cores serve them.
        server
            .wait_for_log("Each CPU has its own runtime", CONNECT_DEADLINE)
            .await;
        assert_eq!(
            core_threads(&server),
            cpus(),
            "one core thread for each CPU"
        );
        assert_eq!(listeners(server.port), cpus(), "one listener for each CPU");
        // The kernel picks a core for each connection. With this many, a core
        // without one is rare.
        let mut sockets = Vec::new();
        for _ in 0..(4 * cpus()).clamp(8, 64) {
            let mut socket = connect(server.port).await;
            authenticate_v3(&mut socket).await;
            sockets.push(socket);
        }
        join_room(&mut sockets[0]).await;

        server.send_sigterm();
        for (index, socket) in sockets.iter_mut().enumerate() {
            assert_eq!(
                read_close_frame(socket, &format!("connection {index}")).await,
                (4000, "server_shutdown".to_string())
            );
            // Send the close reply, so that the server does not wait for it.
            let _ = socket.flush().await;
        }
        drop(sockets);
        let status = server.wait_for_exit(EXIT_BOUND).await;
        assert!(
            status.success(),
            "a completed drain exits cleanly: {status}"
        );
    }

    #[tokio::test]
    async fn a_drain_closes_the_connections_of_every_core() {
        let config = on_core_runtimes(plain_server_config(reserve_port()));
        let server = spawn_ready_plain_server(config).await;
        drain_closes_every_core(server, async |port| {
            let tcp = TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connect plain socket");
            let request = format!("ws://localhost:{port}/v2/ws");
            let (socket, _) = tokio_tungstenite::client_async(request, tcp)
                .await
                .expect("plain WebSocket upgrade");
            socket
        })
        .await;
    }

    #[tokio::test]
    async fn a_drain_closes_the_tls_connections_of_every_core() {
        let server = spawn_ready_tls_server(|| {
            on_core_runtimes(tls_server_config(
                &fixture("server-cert.pem"),
                &fixture("server-key.pem"),
            ))
        })
        .await;
        drain_closes_every_core(server, connect_wss).await;
    }

    /// The kernel lets processes of one user share a port. Two servers must
    /// not, or each would get a part of the other's connections.
    #[tokio::test]
    async fn a_second_server_on_the_port_does_not_start() {
        let config = on_core_runtimes(plain_server_config(reserve_port()));
        let first = spawn_ready_plain_server(config.clone()).await;
        let mut second = spawn_server(config);
        let status = second.wait_for_exit(FAILURE_EXIT_BOUND).await;
        assert!(!status.success(), "the port is taken: {status}");
        let log = format!("{}{}", second.stdout(), second.stderr());
        assert!(log.contains("Address already in use"), "{log}");
        assert!(!log.contains("Server started"), "{log}");
        assert_eq!(
            listeners(first.port),
            cpus(),
            "only the first server listens"
        );
    }
}

fn unix_epoch_ms_now() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}
