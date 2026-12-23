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

#[global_allocator]
static ALLOCATOR: &stats_alloc::StatsAlloc<std::alloc::System> = &stats_alloc::INSTRUMENTED_SYSTEM;

/// Connections that open before the measurement, so that one-time state (the
/// maps' first tables, the runtime's registries) is not in the result.
const WARMUP_CONNECTIONS: usize = 16;
/// Measured connections, in rooms of two. Client and server ends together stay
/// below a 256-descriptor limit.
const MEASURED_CONNECTIONS: usize = 64;
/// The supervisor, the send task, the receive task and the Ping task.
const TASKS_PER_CONNECTION: usize = 4;
/// Heap bytes per idle connection over plain TCP. This test measures 10,954 to
/// 11,966 bytes: the maps grow in steps, and their shards depend on the CPU
/// count. One more 4 KiB buffer per connection exceeds the ceiling. v0.16.3
/// held 77,059 bytes and five tasks.
const HEAP_BYTES_PER_CONNECTION_CEILING: usize = 14 * 1024;

/// Every wait of this test, so that a server that never answers fails it.
const DEADLINE: Duration = Duration::from_secs(30);

/// A client without tasks and without heap state of its own: a blocking socket.
struct IdleClient(TcpStream);

impl IdleClient {
    fn connect(addr: SocketAddr) -> Self {
        let mut stream = TcpStream::connect_timeout(&addr, DEADLINE).unwrap();
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        stream.set_write_timeout(Some(DEADLINE)).unwrap();
        write!(
            stream,
            "GET /v3/ws HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        )
        .unwrap();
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
        Self(stream)
    }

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
}

/// Open `count` authenticated connections, two in each room.
fn open_rooms(addr: SocketAddr, clients: &mut Vec<IdleClient>, count: usize) {
    for index in clients.len()..clients.len() + count {
        let mut client = IdleClient::connect(addr);
        client.send(r#"{"type":"Authenticate","data":{"app_id":"idle-footprint"}}"#);
        client.wait_for("Authenticated");
        let room = index / 2;
        client.send(&format!(
            r#"{{"type":"JoinRoom","data":{{"game_name":"idle","room_code":"IDL{room:03}","player_name":"P{index}","max_players":2,"supports_authority":false}}}}"#
        ));
        client.wait_for("RoomJoined");
        clients.push(client);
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

async fn idle_server() -> Arc<EnhancedGameServer> {
    let config = ServerConfig {
        app_id_allowlist_enabled: false,
        max_connections_per_ip: WARMUP_CONNECTIONS + MEASURED_CONNECTIONS,
        ping_timeout: Duration::from_secs(3_600),
        websocket_config: WebSocketConfig {
            // On, as in production, but with no Ping during the test.
            server_ping_interval_secs: 3_600,
            ..WebSocketConfig::default()
        },
        ..ServerConfig::default()
    };
    create_test_server_with_config(config, ProtocolConfig::default()).await
}

/// Check the footprint of idle rooms on a server whose tasks run on `runtimes`.
fn check_footprint(name: &str, addr: SocketAddr, runtimes: &[Handle]) -> Vec<IdleClient> {
    let mut clients = Vec::with_capacity(WARMUP_CONNECTIONS + MEASURED_CONNECTIONS);
    open_rooms(addr, &mut clients, WARMUP_CONNECTIONS);
    let (heap_before, tasks_before) = settled_footprint(runtimes);
    open_rooms(addr, &mut clients, MEASURED_CONNECTIONS);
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
        heap_per_connection <= HEAP_BYTES_PER_CONNECTION_CEILING,
        "an idle connection holds {heap_per_connection} heap bytes, over its \
         {HEAP_BYTES_PER_CONNECTION_CEILING}-byte ceiling"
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

/// An idle connection keeps four tasks and a bounded heap.
fn idle_connection_keeps_four_tasks_and_a_bounded_heap() {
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
    ));
    runtime.block_on(running.shutdown());
}

/// The same holds with one runtime for each CPU, also for the connections that
/// moved to their room's core.
#[cfg(all(feature = "core-runtimes", unix))]
fn idle_connection_on_core_runtimes_keeps_the_same_footprint() {
    use signal_fish_server::websocket::{
        bind_shared_tcp_listeners, serve_with_http_header_deadline, CoreThreads, HttpServeTimeouts,
    };

    let runtime = server_runtime();
    let (shutdown, on_shutdown) = tokio::sync::watch::channel(false);
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let (server, addr, mut cores) = runtime.block_on(async {
        let server = idle_server().await;
        let app = create_standalone_router("http://localhost:3000").with_state(server.clone());
        let service = app.into_make_service_with_connect_info::<SocketAddr>();
        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        let listeners = bind_shared_tcp_listeners(any, 0, 2.try_into().unwrap()).unwrap();
        let addr = listeners[0].local_addr().unwrap();
        let cores = CoreThreads::start(listeners, move |listener| {
            started.send(Handle::current()).unwrap();
            let serve = serve_with_http_header_deadline(
                listener,
                service.clone(),
                HttpServeTimeouts::production(DEADLINE),
                on_shutdown.clone(),
            );
            async move { Ok(serve.await?) }
        });
        (server, addr, cores.await.unwrap())
    });
    let mut runtimes = vec![runtime.handle().clone()];
    runtimes.extend((0..2).map(|_| starts.blocking_recv().unwrap()));

    drop(check_footprint(
        "IDLE_CONNECTION_FOOTPRINT_ON_CORES",
        addr,
        &runtimes,
    ));

    server.begin_shutdown_drain();
    server.close_connections_for_shutdown();
    shutdown.send_replace(true);
    runtime.block_on(async {
        cores.served().await.unwrap();
        cores.stop().await;
    });
}

fn main() {
    allocation_harness::run_trials(vec![
        allocation_harness::trial(
            "idle_connection_keeps_four_tasks_and_a_bounded_heap",
            idle_connection_keeps_four_tasks_and_a_bounded_heap,
        ),
        #[cfg(all(feature = "core-runtimes", unix))]
        allocation_harness::trial(
            "idle_connection_on_core_runtimes_keeps_the_same_footprint",
            idle_connection_on_core_runtimes_keeps_the_same_footprint,
        ),
    ]);
}
