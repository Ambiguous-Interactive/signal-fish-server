//! What an idle connection costs a running server: its tasks and its heap (#2019).
//!
//! Near-idle rooms are limited by memory on a small host, so each task and
//! each buffer that a waiting connection holds lowers the number of rooms.

mod test_helpers;

mod allocation_harness;

use signal_fish_server::config::{ProtocolConfig, WebSocketConfig};
use signal_fish_server::server::{EnhancedGameServer, ServerConfig};
use signal_fish_server::websocket::create_standalone_router;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};
use test_helpers::{create_test_server_with_config, RunningTestServer};
use tokio::runtime::Handle;

#[cfg(feature = "tls")]
use signal_fish_server::config::{
    ClientAuthMode, TlsCryptoProvider, TlsServerConfig, TransportSecurityConfig,
};
#[cfg(feature = "tls")]
use std::io::{BufRead, BufReader};
#[cfg(feature = "tls")]
use std::path::PathBuf;
#[cfg(feature = "tls")]
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
#[cfg(feature = "tls")]
use test_helpers::create_test_server_with_transport_security;

#[global_allocator]
static ALLOCATOR: &stats_alloc::StatsAlloc<std::alloc::System> = &stats_alloc::INSTRUMENTED_SYSTEM;

/// Connections that open before the measurement, so that one-time state (the
/// maps' first tables, the runtime's registries) is not in the result.
const WARMUP_CONNECTIONS: usize = 16;
/// Measured connections. Client and server ends together stay
/// below a 256-descriptor limit.
const MEASURED_CONNECTIONS: usize = 64;
/// The supervisor, the send task and the receive task.
const TASKS_PER_CONNECTION: usize = 3;
/// Heap bytes per idle connection over plain TCP. This test measures about 8.5
/// KiB on Linux and about 9.8 KiB on macOS: the maps grow in steps, and macOS
/// native synchronization state allocates more heap per connection. v0.16.3
/// held 77,059 bytes and five tasks; v0.18.0 held four tasks and about 11,683
/// bytes. The ceiling guards the 512-byte read buffer, the writer-owned Ping
/// schedule, the boxed client and session map values, the lazily allocated
/// outbound queue state, the compact resolved app context, the shared
/// lifecycle identity, the compact request identity and pre-issued credential,
/// and the bounded connection-map shard tables.
#[cfg(target_os = "macos")]
const HEAP_BYTES_PER_CONNECTION_CEILING: usize = 10_496;
#[cfg(not(target_os = "macos"))]
const HEAP_BYTES_PER_CONNECTION_CEILING: usize = 9_216;
/// Heap bytes per idle connection over TLS with lean buffers. This test
/// measures about 13.5 KiB with `tls` and 13.9 KiB with all features: the maps
/// grow in steps, and their shards depend on the CPU count. The ceiling guards
/// the lean TLS record state and the 3-task connection footprint. Pre-#2219
/// held about 16.5 KiB and four tasks. Every run must stay under the ceiling.
#[cfg(feature = "tls")]
const HEAP_BYTES_PER_TLS_CONNECTION_CEILING: usize = 15 * 1024;
/// Fresh server measurements in the TLS trial. Every run must pass.
#[cfg(feature = "tls")]
const TLS_TRIAL_RUNS: usize = 3;

/// Every wait of this test, so that a server that never answers fails it.
const DEADLINE: Duration = Duration::from_secs(30);

/// A blocking client. The plain path keeps it in process with no server tasks;
/// the TLS helper keeps its TLS state in another process.
struct IdleClient<S>(S);

fn upgrade_stream<S: Read + Write>(stream: &mut S, addr: SocketAddr) {
    write!(
        stream,
        "GET /v3/ws HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    )
    .unwrap();
    stream.flush().unwrap();
    // One byte at a time: the first frame can follow the response at once.
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        response.push(byte[0]);
    }
    assert!(
        response.starts_with(b"HTTP/1.1 101"),
        "upgrade refused: {}",
        String::from_utf8_lossy(&response)
    );
}

impl IdleClient<TcpStream> {
    fn connect(addr: SocketAddr) -> Self {
        let mut stream = TcpStream::connect_timeout(&addr, DEADLINE).unwrap();
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        stream.set_write_timeout(Some(DEADLINE)).unwrap();
        upgrade_stream(&mut stream, addr);
        Self(stream)
    }
}

impl<S: Read + Write> IdleClient<S> {
    /// Send one text frame, masked with a zero key.
    fn send(&mut self, text: &str) {
        // RFC 6455 requires the shortest length encoding.
        let mut frame = vec![0x81];
        match u8::try_from(text.len()) {
            Ok(length) if length < 126 => frame.push(0x80 | length),
            _ => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&u16::try_from(text.len()).unwrap().to_be_bytes());
            }
        }
        frame.extend_from_slice(&[0; 4]);
        frame.extend_from_slice(text.as_bytes());
        self.0.write_all(&frame).unwrap();
        self.0.flush().unwrap();
    }

    /// Read text frames until one is a message of this type.
    fn wait_for(&mut self, message_type: &str) {
        let expected = format!("\"type\":\"{message_type}\"");
        loop {
            let mut head = [0; 2];
            self.0.read_exact(&mut head).unwrap();
            let length = match head[1] {
                126 => {
                    let mut extended = [0; 2];
                    self.0.read_exact(&mut extended).unwrap();
                    u64::from(u16::from_be_bytes(extended))
                }
                127 => {
                    let mut extended = [0; 8];
                    self.0.read_exact(&mut extended).unwrap();
                    u64::from_be_bytes(extended)
                }
                length => u64::from(length),
            };
            let mut body = vec![0; usize::try_from(length).unwrap()];
            self.0.read_exact(&mut body).unwrap();
            let text = String::from_utf8_lossy(&body);
            assert_eq!(head[0], 0x81, "expected a text frame, got {text}");
            assert!(!text.contains("\"type\":\"Error\""), "server error: {text}");
            if text.contains(&expected) {
                return;
            }
        }
    }

    fn authenticate_and_join(&mut self, index: usize, players: usize) {
        self.send(r#"{"type":"Authenticate","data":{"app_id":"idle-footprint"}}"#);
        self.wait_for("Authenticated");
        let room = index / players;
        self.send(&format!(
            r#"{{"type":"JoinRoom","data":{{"game_name":"idle","room_code":"IDL{room:03}","player_name":"P{index}","max_players":{players},"supports_authority":false}}}}"#
        ));
        self.wait_for("RoomJoined");
    }

    #[cfg(feature = "allocation-tracking")]
    fn send_close(&mut self) {
        self.0.write_all(&[0x88, 0x80, 0, 0, 0, 0]).unwrap();
        self.0.flush().unwrap();
    }
}

/// Connection sets that can add authenticated clients to the measurement.
trait FootprintClients {
    fn connection_count(&self) -> usize;
    fn open(&mut self, addr: SocketAddr, count: usize, players: usize);
}

struct IdleClients {
    clients: Vec<IdleClient<TcpStream>>,
    next_index: usize,
}

impl IdleClients {
    fn new() -> Self {
        Self {
            clients: Vec::with_capacity(WARMUP_CONNECTIONS + MEASURED_CONNECTIONS),
            next_index: 0,
        }
    }

    #[cfg(feature = "allocation-tracking")]
    fn starting_at(next_index: usize) -> Self {
        Self {
            clients: Vec::with_capacity(WARMUP_CONNECTIONS + MEASURED_CONNECTIONS),
            next_index,
        }
    }
}

impl FootprintClients for IdleClients {
    fn connection_count(&self) -> usize {
        self.clients.len()
    }

    /// Open `count` authenticated connections, with `players` in each room.
    fn open(&mut self, addr: SocketAddr, count: usize, players: usize) {
        for _ in 0..count {
            let index = self.next_index;
            self.next_index = self.next_index.saturating_add(1);
            let mut client = IdleClient::connect(addr);
            client.authenticate_and_join(index, players);
            self.clients.push(client);
        }
    }
}

fn live_heap_bytes() -> usize {
    let stats = ALLOCATOR.stats();
    stats.bytes_allocated - stats.bytes_deallocated
}

/// The live heap and task count, once neither has changed for a while.
fn settled_footprint(runtimes: &[Handle]) -> (usize, usize) {
    let footprint = || {
        let tasks = runtimes.iter().map(|on| on.metrics().num_alive_tasks());
        (live_heap_bytes(), tasks.sum())
    };
    let started = Instant::now();
    let mut last = footprint();
    let mut unchanged_since = started;
    loop {
        std::thread::sleep(Duration::from_millis(20));
        let now = footprint();
        if now != last {
            last = now;
            unchanged_since = Instant::now();
        } else if unchanged_since.elapsed() >= Duration::from_millis(500) {
            return now;
        }
        assert!(
            started.elapsed() < DEADLINE,
            "the server's heap and tasks never settled: {now:?}"
        );
    }
}

fn idle_server_config() -> ServerConfig {
    ServerConfig {
        app_id_allowlist_enabled: false,
        max_connections_per_ip: WARMUP_CONNECTIONS + MEASURED_CONNECTIONS,
        ping_timeout: Duration::from_secs(3_600),
        websocket_config: WebSocketConfig {
            // On, as in production, but with no Ping during the test.
            server_ping_interval_secs: 3_600,
            ..WebSocketConfig::default()
        },
        ..ServerConfig::default()
    }
}

async fn idle_server() -> Arc<EnhancedGameServer> {
    create_test_server_with_config(idle_server_config(), ProtocolConfig::default()).await
}

/// Check the footprint of idle rooms with `players` each on a server whose tasks
/// run on `runtimes`.
fn check_footprint<C: FootprintClients>(
    name: &str,
    addr: SocketAddr,
    runtimes: &[Handle],
    players: usize,
    ceiling: usize,
    mut clients: C,
) -> C {
    clients.open(addr, WARMUP_CONNECTIONS, players);
    assert_eq!(
        clients.connection_count(),
        WARMUP_CONNECTIONS,
        "warmup connection count"
    );
    let (heap_before, tasks_before) = settled_footprint(runtimes);
    clients.open(addr, MEASURED_CONNECTIONS, players);
    assert_eq!(
        clients.connection_count(),
        WARMUP_CONNECTIONS + MEASURED_CONNECTIONS,
        "measured connection count"
    );
    let (heap_after, tasks_after) = settled_footprint(runtimes);

    let heap_per_connection = (heap_after - heap_before) / MEASURED_CONNECTIONS;
    let tasks = tasks_after - tasks_before;
    println!(
        "{name} connections={MEASURED_CONNECTIONS} tasks={tasks} \
         heap_per_connection={heap_per_connection}"
    );
    assert_eq!(
        tasks,
        TASKS_PER_CONNECTION * MEASURED_CONNECTIONS,
        "{MEASURED_CONNECTIONS} idle connections must keep {TASKS_PER_CONNECTION} tasks each"
    );
    assert!(
        heap_per_connection <= ceiling,
        "an idle connection holds {heap_per_connection} heap bytes, over its {ceiling}-byte ceiling"
    );
    clients
}

/// The server has its own worker thread: the clients block the test's thread.
fn server_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

/// An idle connection keeps three tasks and a bounded heap.
fn idle_connection_keeps_three_tasks_and_a_bounded_heap() {
    let runtime = server_runtime();
    let running = runtime.block_on(async {
        let server = idle_server().await;
        let router = create_standalone_router("http://localhost:3000").with_state(server.clone());
        RunningTestServer::spawn(server, router).await
    });
    drop(check_footprint(
        "IDLE_CONNECTION_FOOTPRINT",
        running.addr(),
        &[runtime.handle().clone()],
        2,
        HEAP_BYTES_PER_CONNECTION_CEILING,
        IdleClients::new(),
    ));
    runtime.block_on(running.shutdown());
}

/// The same holds for the connections of a room that has a core of its own.
#[cfg(all(feature = "core-runtimes", unix))]
fn idle_connection_on_core_runtimes_keeps_the_same_footprint() {
    use signal_fish_server::websocket::CoreThreads;

    let runtime = server_runtime();
    let (running, cores) = runtime.block_on(async {
        let server = idle_server().await;
        let (count, min_connections) = (2.try_into().unwrap(), 3.try_into().unwrap());
        let cores = CoreThreads::start(count, min_connections).await.unwrap();
        server.run_larger_rooms_on(&cores);
        let router = create_standalone_router("http://localhost:3000").with_state(server.clone());
        (RunningTestServer::spawn(server, router).await, cores)
    });
    let mut runtimes = vec![runtime.handle().clone()];
    runtimes.extend(cores.handles().iter().cloned());

    let clients = check_footprint(
        "IDLE_CONNECTION_FOOTPRINT_ON_CORES",
        running.addr(),
        &runtimes,
        4,
        HEAP_BYTES_PER_CONNECTION_CEILING,
        IdleClients::new(),
    );
    let on_cores = cores.handles().iter();
    let on_cores = on_cores.map(|core| core.metrics().num_alive_tasks());
    assert_eq!(
        on_cores.sum::<usize>(),
        (TASKS_PER_CONNECTION - 1) * clients.connection_count(),
        "every task but the supervisor moved to its room's core"
    );
    drop(clients);
    runtime.block_on(async {
        running.shutdown().await;
        cores.stop().await;
    });
}

/// Connections that stay open while the close measurement runs, so one-time
/// maps, room tables, and client buffers stay in the baseline.
#[cfg(feature = "allocation-tracking")]
const CLOSE_WARMUP_CONNECTIONS: usize = 16;
/// Connections closed at once while their room cleanup waits.
#[cfg(feature = "allocation-tracking")]
const CLOSE_MEASURED_CONNECTIONS: usize = 64;
/// Inbound frame size that grows every measured connection's read buffer before
/// it closes. Without early socket release, that buffer stays while cleanup waits.
#[cfg(feature = "allocation-tracking")]
const CLOSE_READ_BUFFER_FRAME_BYTES: usize = 8 * 1024;
/// Heap bytes per closed connection while its room cleanup waits. This test
/// measures about 9.9 KiB locally; retaining the grown receive buffer raises it
/// to about 20.5 KiB. See the performance ledger.
#[cfg(feature = "allocation-tracking")]
const CLOSE_HEAP_BYTES_PER_CONNECTION_CEILING: usize = 12 * 1024;
/// Tasks per closed connection while its room cleanup waits.
#[cfg(feature = "allocation-tracking")]
const CLOSE_TASKS_PER_CONNECTION_CEILING: usize = 4;

/// A mass close keeps bounded per-connection heap and tasks while room cleanup
/// waits. The warmup connections stay open, so the baseline holds one-time
/// server state; the measured connections are dropped before measurement.
#[cfg(feature = "allocation-tracking")]
fn closed_connections_keep_a_bounded_heap_while_cleanup_waits() {
    use signal_fish_server::server::allocation_benchmark::install_close_cleanup_test_gate;

    let runtime = server_runtime();
    let (running, server) = runtime.block_on(async {
        let server = idle_server().await;
        let router = create_standalone_router("http://localhost:3000").with_state(server.clone());
        let running = RunningTestServer::spawn(server.clone(), router).await;
        (running, server)
    });
    let runtimes = [runtime.handle().clone()];

    let mut warmup = IdleClients::new();
    warmup.open(running.addr(), CLOSE_WARMUP_CONNECTIONS, 2);
    let (heap_baseline, tasks_baseline) = settled_footprint(&runtimes);

    let mut measured = IdleClients::starting_at(CLOSE_WARMUP_CONNECTIONS);
    measured.open(running.addr(), CLOSE_MEASURED_CONNECTIONS, 2);
    assert_eq!(
        measured.connection_count(),
        CLOSE_MEASURED_CONNECTIONS,
        "measured connection count"
    );

    let gate = install_close_cleanup_test_gate(&server);
    {
        let invalid_frame = format!(
            r#"{{"type":"NotAMessage","data":"{}"}}"#,
            "x".repeat(CLOSE_READ_BUFFER_FRAME_BYTES)
        );
        for client in &mut measured.clients {
            client.send(&invalid_frame);
        }
    }
    for client in &mut measured.clients {
        client.send_close();
    }
    drop(measured);

    runtime.block_on(async {
        tokio::time::timeout(
            DEADLINE,
            gate.wait_until_entered(CLOSE_MEASURED_CONNECTIONS),
        )
        .await
        .expect("all closed connections reach the room-cleanup pause");
    });
    let (heap_paused, tasks_paused) = settled_footprint(&runtimes);
    let heap_delta = heap_paused.saturating_sub(heap_baseline);
    let heap_per_connection = heap_delta / CLOSE_MEASURED_CONNECTIONS;
    let tasks_delta = tasks_paused.saturating_sub(tasks_baseline);
    let tasks_per_connection = tasks_delta / CLOSE_MEASURED_CONNECTIONS;
    println!(
        "CLOSE_CONNECTION_FOOTPRINT connections={CLOSE_MEASURED_CONNECTIONS} \
         tasks={tasks_delta} tasks_per_connection={tasks_per_connection} \
         heap={heap_delta} heap_per_connection={heap_per_connection}"
    );
    assert!(
        heap_paused >= heap_baseline,
        "paused cleanup heap {heap_paused} is below baseline {heap_baseline}"
    );
    assert!(
        heap_per_connection <= CLOSE_HEAP_BYTES_PER_CONNECTION_CEILING,
        "a closed connection retains {heap_per_connection} heap bytes while cleanup waits, over its {CLOSE_HEAP_BYTES_PER_CONNECTION_CEILING}-byte ceiling"
    );
    let task_ceiling =
        CLOSE_TASKS_PER_CONNECTION_CEILING.saturating_mul(CLOSE_MEASURED_CONNECTIONS);
    assert!(
        tasks_delta <= task_ceiling,
        "closed connections retain {tasks_delta} tasks ({tasks_per_connection} per connection) while cleanup waits, over the {task_ceiling}-task ceiling"
    );

    gate.release();
    drop(warmup);
    runtime.block_on(running.shutdown());
}

#[cfg(feature = "tls")]
const TLS_IDLE_CLIENT_ENV: &str = "SIGNAL_FISH_TLS_IDLE_CLIENT";

#[cfg(feature = "tls")]
fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/tls")
        .join(name)
}

#[cfg(feature = "tls")]
fn tls_test_config() -> TlsServerConfig {
    TlsServerConfig {
        enabled: true,
        certificate_path: Some(fixture("server-cert.pem").to_string_lossy().into_owned()),
        private_key_path: Some(fixture("server-key.pem").to_string_lossy().into_owned()),
        client_ca_cert_path: None,
        client_auth: ClientAuthMode::None,
        crypto_provider: TlsCryptoProvider::Ring,
        lean_buffers: true,
    }
}

#[cfg(feature = "tls")]
fn tls_client_config() -> Arc<rustls::ClientConfig> {
    use rustls_pki_types::{pem::PemObject, CertificateDer};

    let certificate =
        CertificateDer::from_pem_file(fixture("cert.pem")).expect("parse test CA certificate");
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate).expect("trust test CA");
    #[allow(deprecated)] // ring is the provider that the test server uses.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("configure TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
}

#[cfg(feature = "tls")]
type TlsIdleClient = IdleClient<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>;

#[cfg(feature = "tls")]
fn connect_tls_client(addr: SocketAddr, config: &Arc<rustls::ClientConfig>) -> TlsIdleClient {
    use rustls_pki_types::ServerName;

    let mut stream = TcpStream::connect_timeout(&addr, DEADLINE).unwrap();
    stream.set_read_timeout(Some(DEADLINE)).unwrap();
    stream.set_write_timeout(Some(DEADLINE)).unwrap();
    let mut connection = rustls::ClientConnection::new(
        Arc::clone(config),
        ServerName::try_from("localhost").expect("test server name"),
    )
    .unwrap();
    loop {
        let (read, written) = connection
            .complete_io(&mut stream)
            .expect("complete TLS handshake");
        if !connection.is_handshaking() {
            break;
        }
        assert!(read > 0 || written > 0, "TLS handshake made no progress");
    }
    let mut tls = rustls::StreamOwned::new(connection, stream);
    upgrade_stream(&mut tls, addr);
    IdleClient(tls)
}

/// Runs blocking TLS clients in another process, so their TLS state stays out
/// of the server process heap.
#[cfg(feature = "tls")]
struct TlsClientProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    reply: String,
}

#[cfg(feature = "tls")]
impl TlsClientProcess {
    fn spawn() -> Self {
        let executable = std::env::current_exe().expect("locate TLS idle client executable");
        let mut child = Command::new(executable)
            .env(TLS_IDLE_CLIENT_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn TLS idle client");
        let stdin = child.stdin.take().expect("TLS idle client stdin");
        let stdout = BufReader::new(child.stdout.take().expect("TLS idle client stdout"));
        Self {
            child,
            stdin,
            stdout,
            reply: String::with_capacity(32),
        }
    }

    fn open(&mut self, addr: SocketAddr, start: usize, count: usize, players: usize) {
        writeln!(self.stdin, "OPEN {addr} {start} {count} {players}")
            .expect("send TLS idle client command");
        self.stdin.flush().expect("flush TLS idle client command");
        self.reply.clear();
        let read = self
            .stdout
            .read_line(&mut self.reply)
            .expect("read TLS idle client reply");
        assert!(
            read > 0,
            "TLS idle client exited before opening {count} connections: {:?}",
            self.child.try_wait().expect("poll TLS idle client")
        );
        assert_eq!(
            self.reply.trim(),
            "READY",
            "TLS idle client failed: {}",
            self.reply.trim()
        );
    }
}

#[cfg(feature = "tls")]
impl Drop for TlsClientProcess {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "QUIT");
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(feature = "tls")]
struct TlsIdleClients {
    helper: TlsClientProcess,
    opened: usize,
}

#[cfg(feature = "tls")]
impl TlsIdleClients {
    fn new() -> Self {
        Self {
            helper: TlsClientProcess::spawn(),
            opened: 0,
        }
    }
}

#[cfg(feature = "tls")]
impl FootprintClients for TlsIdleClients {
    fn connection_count(&self) -> usize {
        self.opened
    }

    fn open(&mut self, addr: SocketAddr, count: usize, players: usize) {
        self.helper.open(addr, self.opened, count, players);
        self.opened += count;
    }
}

#[cfg(feature = "tls")]
fn tls_idle_helper_main() {
    let config = tls_client_config();
    let stdin = std::io::stdin();
    let mut opened: Vec<TlsIdleClient> = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        if stdin.read_line(&mut line).unwrap() == 0 {
            break;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        match fields.as_slice() {
            ["OPEN", addr, start, count, players] => {
                let addr: SocketAddr = addr.parse().unwrap();
                let start: usize = start.parse().unwrap();
                let count: usize = count.parse().unwrap();
                let players: usize = players.parse().unwrap();
                for index in start..start + count {
                    let mut client = connect_tls_client(addr, &config);
                    client.authenticate_and_join(index, players);
                    opened.push(client);
                }
                println!("READY");
                std::io::stdout().flush().unwrap();
            }
            ["QUIT"] => break,
            [] => {}
            other => panic!("unknown TLS idle client command: {other:?}"),
        }
    }
    drop(opened);
}

#[cfg(feature = "tls")]
struct RunningTlsTestServer {
    addr: SocketAddr,
    server: Arc<EnhancedGameServer>,
    handle: axum_server::Handle<SocketAddr>,
    serve_task: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
    shutdown_complete: bool,
}

#[cfg(feature = "tls")]
impl RunningTlsTestServer {
    async fn spawn(
        server: Arc<EnhancedGameServer>,
        router: axum::Router,
        tls: TlsServerConfig,
    ) -> Self {
        let tls_config =
            signal_fish_server::security::build_rustls_config(&tls).expect("build TLS test config");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind TLS test listener");
        let addr = listener
            .local_addr()
            .expect("read TLS test listener address");
        let handle = axum_server::Handle::new();
        let acceptor = signal_fish_server::security::BuiltInTlsAcceptor::new(
            signal_fish_server::websocket::ConfiguredAcceptor,
            tls_config,
            tls.lean_buffers,
        );
        let make_service = router.into_make_service_with_connect_info::<SocketAddr>();
        let serve_task = tokio::spawn(
            axum_server::from_tcp(listener)
                .expect("create TLS test server")
                .handle(handle.clone())
                .acceptor(acceptor)
                .serve(make_service),
        );
        Self {
            addr,
            server,
            handle,
            serve_task: Some(serve_task),
            shutdown_complete: false,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    async fn shutdown(mut self) {
        self.server.begin_shutdown_drain();
        self.server.close_connections_for_shutdown();

        let settle_timeout =
            signal_fish_server::websocket::registered_connection_shutdown_settle_timeout();
        let remaining = self
            .server
            .wait_for_shutdown_connections(settle_timeout)
            .await;
        assert_eq!(
            remaining, 0,
            "TLS test server retained {remaining} WebSocket handler(s) after shutdown"
        );

        self.handle.graceful_shutdown(Some(settle_timeout));
        let mut serve_task = self
            .serve_task
            .take()
            .expect("TLS test server serve task missing");
        match tokio::time::timeout(settle_timeout, &mut serve_task).await {
            Ok(result) => result
                .expect("TLS test server task panicked")
                .expect("TLS test server task failed"),
            Err(_) => {
                self.handle.shutdown();
                serve_task.abort();
                let _ = serve_task.await;
                panic!("TLS test server task did not stop after connection drain");
            }
        }
        self.shutdown_complete = true;
    }
}

#[cfg(feature = "tls")]
impl Drop for RunningTlsTestServer {
    fn drop(&mut self) {
        self.server.begin_shutdown_drain();
        self.server.close_connections_for_shutdown();
        self.handle.shutdown();
        if let Some(serve_task) = self.serve_task.take() {
            serve_task.abort();
        }
        assert!(
            self.shutdown_complete || std::thread::panicking(),
            "RunningTlsTestServer dropped without awaiting shutdown()"
        );
    }
}

/// An idle TLS connection keeps three tasks and a bounded heap. Every one of
/// three fresh server runs must stay under the ceiling.
#[cfg(feature = "tls")]
fn idle_tls_connection_keeps_three_tasks_and_a_bounded_heap() {
    for run in 1..=TLS_TRIAL_RUNS {
        let label = format!("IDLE_TLS_CONNECTION_FOOTPRINT_RUN_{run}");
        let runtime = server_runtime();
        let tls = tls_test_config();
        let running = runtime.block_on(async move {
            let transport = TransportSecurityConfig {
                tls: tls.clone(),
                ..TransportSecurityConfig::default()
            };
            let server = create_test_server_with_transport_security(
                idle_server_config(),
                ProtocolConfig::default(),
                transport,
            )
            .await;
            let router =
                create_standalone_router("http://localhost:3000").with_state(server.clone());
            RunningTlsTestServer::spawn(server, router, tls).await
        });
        let clients = check_footprint(
            &label,
            running.addr(),
            &[runtime.handle().clone()],
            2,
            HEAP_BYTES_PER_TLS_CONNECTION_CEILING,
            TlsIdleClients::new(),
        );
        drop(clients);
        runtime.block_on(running.shutdown());
    }
}

fn main() {
    #[cfg(feature = "tls")]
    if std::env::var_os(TLS_IDLE_CLIENT_ENV).is_some() {
        tls_idle_helper_main();
        return;
    }
    allocation_harness::run_trials(vec![
        allocation_harness::trial(
            "idle_connection_keeps_three_tasks_and_a_bounded_heap",
            idle_connection_keeps_three_tasks_and_a_bounded_heap,
        ),
        #[cfg(all(feature = "core-runtimes", unix))]
        allocation_harness::trial(
            "idle_connection_on_core_runtimes_keeps_the_same_footprint",
            idle_connection_on_core_runtimes_keeps_the_same_footprint,
        ),
        #[cfg(feature = "allocation-tracking")]
        allocation_harness::trial(
            "closed_connections_keep_a_bounded_heap_while_cleanup_waits",
            closed_connections_keep_a_bounded_heap_while_cleanup_waits,
        ),
        #[cfg(feature = "tls")]
        allocation_harness::trial(
            "idle_tls_connection_keeps_three_tasks_and_a_bounded_heap",
            idle_tls_connection_keeps_three_tasks_and_a_bounded_heap,
        ),
    ]);
}
