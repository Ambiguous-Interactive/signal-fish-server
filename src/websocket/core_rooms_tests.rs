//! Rooms on per-core runtimes, over real sockets (#2128).

use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use super::core_home::CoreId;
use super::{ConnectionHome, CoreThreads, HttpServeTimeouts};
use crate::protocol::{ClientMessage, PlayerId, RoomJoinedPayload, ServerMessage};
use crate::server::{EnhancedGameServer, ServerConfig};

const PATIENCE: Duration = Duration::from_secs(10);

/// A runtime that a test can drop on an async thread, also when it fails.
struct SharedRuntime(Option<tokio::runtime::Runtime>);

impl SharedRuntime {
    fn start() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build();
        Self(Some(runtime.expect("a shared runtime")))
    }

    fn handle(&self) -> &Handle {
        self.0.as_ref().expect("the runtime").handle()
    }
}

impl Drop for SharedRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// A server with per-core runtimes. Its shared runtime is not the test's, so
/// that a test can see who wakes up.
struct CoreServer {
    server: Arc<EnhancedGameServer>,
    address: SocketAddr,
    /// The shared runtime, and then the cores.
    ids: Vec<CoreId>,
    shared: SharedRuntime,
    cores: CoreThreads,
    served: tokio::task::JoinHandle<std::io::Result<()>>,
    shutdown: watch::Sender<bool>,
}

impl CoreServer {
    async fn start(cores: usize) -> Self {
        let mut config = ServerConfig::default();
        config.websocket_config.server_ping_interval_secs = 0;
        config.drain_grace = Duration::ZERO;
        config.max_connections_per_ip = 10_000;
        config.rate_limit_config.max_join_attempts = 1_000_000;
        config.rate_limit_config.max_room_creations = 1_000_000;
        let server = EnhancedGameServer::new(
            config,
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            crate::database::DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await
        .expect("a server");
        let shared = SharedRuntime::start();
        let count = NonZeroUsize::new(cores).expect("a core");
        let min_connections = crate::config::ServerConfig::default().core_runtimes_min_connections;
        let cores = CoreThreads::start(count, min_connections);
        let cores = shared.handle().spawn(cores).await;
        let cores = cores.expect("a start").expect("the cores start");
        server.run_larger_rooms_on(&cores);
        let ids = (0..).map_while(|index| cores.runtimes().core(index));
        let ids = std::iter::once(CoreId::SHARED).chain(ids).collect();

        let (shutdown, on_shutdown) = watch::channel(false);
        let app = super::create_standalone_router("*").with_state(Arc::clone(&server));
        let service = app.into_make_service_with_connect_info::<SocketAddr>();
        let (address, on_address) = oneshot::channel();
        let served = shared.handle().spawn(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let _ = address.send(listener.local_addr()?);
            let timeouts = HttpServeTimeouts::production(PATIENCE);
            super::serve_with_http_header_deadline(listener, service, timeouts, on_shutdown).await
        });
        let address = on_address.await.expect("an address");
        Self {
            server,
            address,
            ids,
            shared,
            cores,
            served,
            shutdown,
        }
    }

    async fn connect(&self) -> Player {
        let address = self.address;
        let tcp = TcpStream::connect(address).await.expect("a connection");
        tcp.set_nodelay(true).expect("no delay");
        let (socket, _) = tokio_tungstenite::client_async(format!("ws://{address}/v3/ws"), tcp)
            .await
            .expect("an upgrade");
        Player { socket }
    }

    fn home(&self, player: PlayerId) -> Arc<ConnectionHome> {
        let lifecycle = self.server.client_lifecycle(&player).expect("a connection");
        Arc::clone(lifecycle.home().expect("a home"))
    }

    /// How often each thread of the shared runtime and each core went to sleep.
    fn parks(&self) -> Vec<u64> {
        let runtimes = std::iter::once(self.shared.handle()).chain(self.cores.handles());
        runtimes
            .map(Handle::metrics)
            .flat_map(|metrics| {
                let workers = 0..metrics.num_workers();
                workers.map(move |worker| metrics.worker_park_count(worker))
            })
            .collect()
    }

    /// Wait until every thread sleeps and stays asleep.
    async fn settle(&self) -> Vec<u64> {
        for _ in 0..100 {
            let before = self.parks();
            tokio::time::sleep(Duration::from_millis(100)).await;
            if self.parks() == before {
                return before;
            }
        }
        panic!("the server does not come to rest");
    }

    async fn stop(self) {
        self.shutdown.send_replace(true);
        let served = tokio::time::timeout(PATIENCE, self.served).await;
        let served = served.expect("the listener ends").expect("no panic");
        served.expect("a clean end");
        self.cores.stop().await;

        // The runtimes can end while the server still removes players. That
        // must not keep the server alive (#2149).
        let server = Arc::downgrade(&self.server);
        drop((self.server, self.shared));
        let freed = async {
            while server.strong_count() > 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let freed = tokio::time::timeout(PATIENCE, freed).await;
        freed.unwrap_or_else(|_| panic!("the server leaks: {}", server.strong_count()));
    }
}

struct Player {
    socket: WebSocketStream<TcpStream>,
}

impl Player {
    async fn send(&mut self, message: &ClientMessage) {
        let text = serde_json::to_string(message).expect("a message");
        self.socket
            .send(Message::Text(text.into()))
            .await
            .expect("a send");
    }

    /// The next frame, or the code of the server's close.
    async fn next(&mut self) -> Result<ServerMessage, u16> {
        loop {
            let frame = tokio::time::timeout(PATIENCE, self.socket.next())
                .await
                .expect("the server is silent")
                .expect("the stream ended without a close")
                .expect("a frame");
            match frame {
                Message::Text(text) => {
                    return Ok(serde_json::from_str(&text).expect("a server message"))
                }
                Message::Close(close) => return Err(close.expect("a coded close").code.into()),
                _ => {}
            }
        }
    }

    async fn join(&mut self, room: &str, name: &str, players: u8) -> Box<RoomJoinedPayload> {
        let join = ClientMessage::JoinRoom {
            game_name: "core-rooms".to_string(),
            room_code: Some(room.to_string()),
            player_name: name.to_string(),
            max_players: Some(players),
            supports_authority: Some(false),
            relay_transport: None,
            password: None,
            join_only: None,
        };
        let deadline = tokio::time::Instant::now() + PATIENCE;
        self.send(&join).await;
        loop {
            match self.next().await.expect("no close") {
                ServerMessage::RoomJoined(joined) => return joined,
                // A busy machine: too many rooms start at the same time.
                ServerMessage::RoomJoinFailed { reason, .. }
                    if reason.starts_with("lock busy")
                        && tokio::time::Instant::now() < deadline =>
                {
                    self.send(&join).await;
                }
                ServerMessage::RoomJoinFailed { reason, .. } => panic!("no join: {reason}"),
                _ => {}
            }
        }
    }

    async fn play(&mut self, turn: u64) {
        self.send(&ClientMessage::GameData {
            data: serde_json::json!({ "turn": turn }),
            class: None,
            key: None,
        })
        .await;
    }

    /// The sender and the turn of the next game message.
    async fn receive_turn(&mut self) -> Result<(PlayerId, u64), u16> {
        loop {
            if let ServerMessage::GameData {
                from_player, data, ..
            } = self.next().await?
            {
                return Ok((from_player, data["turn"].as_u64().expect("a turn")));
            }
        }
    }
}

/// The reason for per-core runtimes: relaying a message costs no wakeup of
/// another thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_in_a_room_with_a_core_wakes_no_other_thread() {
    const TURNS: u64 = 200;
    let server = CoreServer::start(2).await;
    let mut players = Vec::new();
    let mut ids = Vec::new();
    for name in ["host", "second", "third"] {
        let mut player = server.connect().await;
        ids.push(player.join("CORE01", name, 3).await.player_id);
        players.push(player);
    }
    let cores = ids.iter().map(|id| server.home(*id).core());
    let cores = cores.collect::<Vec<_>>();
    assert_eq!(cores, [server.ids[1]; 3], "one core for the room");
    let before = server.settle().await;

    for turn in 0..TURNS {
        for sender in 0..players.len() {
            players[sender].play(turn).await;
            for (receiver, player) in players.iter_mut().enumerate() {
                if receiver != sender {
                    assert_eq!(player.receive_turn().await, Ok((ids[sender], turn)));
                }
            }
        }
    }
    let woken = server.parks().into_iter().zip(before);
    let woken = woken.map(|(after, before)| after - before);
    let [shared_1, shared_2, room_core, other_core] = woken.collect::<Vec<_>>()[..] else {
        panic!("two shared threads and two cores");
    };
    // One wakeup can serve several messages when this test's thread is faster.
    assert!(
        room_core > TURNS / 10,
        "the room's core woke {room_core} times"
    );
    assert_eq!(other_core, 0, "the other core must sleep on");
    // The server's own timers, but nothing for each message.
    let shared = shared_1 + shared_2;
    assert!(
        shared < TURNS / 10,
        "the shared runtime woke {shared} times"
    );
    drop(players);
    server.stop().await;
}

/// A room of two stays on the shared runtime. The third connection gives the
/// room a core, and the rooms spread over the cores by their relay work.
/// Spectators and reconnecting players also go to the room's core.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_way_into_a_room_leads_to_its_core() {
    let server = CoreServer::start(2).await;
    let mut players = Vec::new();
    for room in ["CORE01", "CORE02"] {
        let mut first = server.connect().await;
        let mut second = server.connect().await;
        let mut third = server.connect().await;
        let first_home = server.home(first.join(room, "first", 4).await.player_id);
        let second_joined = second.join(room, "second", 4).await;
        let second_home = server.home(second_joined.player_id);
        let two = [first_home.core(), second_home.core()];
        assert_eq!(two, [CoreId::SHARED; 2], "a room of two");
        let core = server.home(third.join(room, "third", 4).await.player_id);
        let core = core.core();
        assert_ne!(core, CoreId::SHARED);
        assert_eq!([first_home.core(), second_home.core()], [core; 2]);
        players.push(([first, third], second, second_joined, core));
    }
    assert_ne!(players[0].3, players[1].3, "the rooms share the work");

    for room in ["CORE01", "CORE02"] {
        let (others, second, seat, core) = players.remove(0);
        let mut spectator = server.connect().await;
        spectator
            .send(&ClientMessage::JoinAsSpectator {
                game_name: "core-rooms".to_string(),
                room_code: room.to_string(),
                spectator_name: "watcher".to_string(),
                password: None,
            })
            .await;
        let spectator_id = loop {
            if let ServerMessage::SpectatorJoined(joined) =
                spectator.next().await.expect("no close")
            {
                break joined.spectator_id;
            }
        };
        assert_eq!(server.home(spectator_id).core(), core, "a spectator");

        // The second player loses the connection, and comes back on another.
        drop(second);
        let mut returned = server.connect().await;
        let mut refusal = None;
        let reconnect = async {
            loop {
                returned
                    .send(&ClientMessage::Reconnect {
                        player_id: seat.player_id,
                        room_id: seat.room_id,
                        auth_token: seat.reconnection_token.clone().expect("a token"),
                    })
                    .await;
                let answer = loop {
                    match returned.next().await.expect("no close") {
                        ServerMessage::Reconnected(payload) => break Some(payload.player_id),
                        // The server has not seen the lost connection yet.
                        ServerMessage::ReconnectionFailed { reason, .. } => {
                            refusal = Some(reason);
                            break None;
                        }
                        _ => {}
                    }
                };
                if let Some(player) = answer {
                    break player;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let restored = tokio::time::timeout(PATIENCE, reconnect).await;
        let restored = restored.unwrap_or_else(|_| panic!("no reconnect: {refusal:?}"));
        assert_eq!(restored, seat.player_id);
        assert_eq!(server.home(restored).core(), core, "a reconnected player");
        drop((others, spectator, returned));
    }
    server.stop().await;
}

/// Connections change the runtime all the time, more often than their rooms ask
/// for. Every message arrives once and in order, and a drain in the middle
/// closes every connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn players_keep_every_message_while_they_change_cores() {
    const CORES: usize = 4;
    const GROUPS: usize = 8;
    const PLAYERS: usize = 3;
    const ROUNDS: usize = 30;
    const TURNS: u64 = 10;
    let server = Arc::new(CoreServer::start(CORES).await);
    let groups = (0..GROUPS)
        .map(|group| {
            let server = Arc::clone(&server);
            tokio::spawn(async move {
                let mut players = Vec::new();
                for _ in 0..PLAYERS {
                    players.push(server.connect().await);
                }
                let mut homes = Vec::new();
                for round in 0..ROUNDS {
                    let room = format!("G{group:02}R{round:02}");
                    let mut ids = Vec::new();
                    for (index, player) in players.iter_mut().enumerate() {
                        let name = format!("player-{index}");
                        ids.push(player.join(&room, &name, 3).await.player_id);
                    }
                    homes = ids.iter().map(|id| server.home(*id)).collect::<Vec<_>>();
                    let core = homes[0].core();
                    assert_ne!(core, CoreId::SHARED, "{room}");
                    assert!(homes.iter().all(|home| home.core() == core), "{room}");
                    for (turn, step) in (0..TURNS).zip(group + round..) {
                        for player in &mut players {
                            player.play(turn).await;
                        }
                        homes[step % PLAYERS].move_to(server.ids[step % server.ids.len()]);
                    }
                    for (receiver, player) in players.iter_mut().enumerate() {
                        let mut next = [0; PLAYERS];
                        next[receiver] = TURNS;
                        while next != [TURNS; PLAYERS] {
                            let (from, turn) = player.receive_turn().await.expect("no close");
                            let sender = ids.iter().position(|id| *id == from);
                            let next = &mut next[sender.expect("a player of the room")];
                            assert_eq!(turn, *next, "{room}");
                            *next += 1;
                        }
                    }
                    for player in &mut players {
                        player.send(&ClientMessage::LeaveRoom).await;
                    }
                    for player in &mut players {
                        while !matches!(player.next().await, Ok(ServerMessage::RoomLeft)) {}
                    }
                }
                (players, homes)
            })
        })
        .collect::<Vec<_>>();
    let (mut players, mut homes) = (Vec::new(), Vec::new());
    for group in groups {
        let (group_players, group_homes) = group.await.expect("a group");
        players.extend(group_players);
        homes.extend(group_homes);
    }

    // Every player joins again, and the drain meets the moves.
    let ids = server.ids.clone();
    let moves = Arc::new(AtomicUsize::new(0));
    let mover = tokio::spawn({
        let moves = Arc::clone(&moves);
        async move {
            // Each visit gives a connection another core than its last visit.
            for pass in 0.. {
                for (index, home) in homes.iter().enumerate() {
                    let core = ids[(index + pass) % ids.len()];
                    moves.fetch_add(usize::from(home.core() != core), Ordering::Relaxed);
                    home.move_to(core);
                    tokio::task::yield_now().await;
                }
            }
        }
    });
    // The moves do not end by themselves: two moves for each connection and
    // more, before any join helps.
    let moving = async {
        while moves.load(Ordering::Relaxed) <= 2 * GROUPS * PLAYERS {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let moving = tokio::time::timeout(PATIENCE, moving).await;
    moving.expect("the connections keep moving");
    let joins = players.into_iter().enumerate().map(|(index, mut player)| {
        tokio::spawn(async move {
            let join = ClientMessage::JoinRoom {
                game_name: "core-rooms".to_string(),
                room_code: Some(format!("DRAIN{}", index % 5)),
                player_name: format!("player-{index}"),
                max_players: Some(8),
                supports_authority: Some(false),
                relay_transport: None,
                password: None,
                join_only: None,
            };
            player.send(&join).await;
            loop {
                if let Err(code) = player.next().await {
                    return code;
                }
            }
        })
    });
    let joins = joins.collect::<Vec<_>>();
    let (process_shutdown, _) = watch::channel(false);
    crate::server::run_drain_choreography(&server.server, process_shutdown).await;
    for join in joins {
        assert_eq!(join.await.expect("a player"), 4000);
    }
    assert!(!mover.is_finished(), "the moves go on during the drain");
    mover.abort();
    let Ok(server) = Arc::try_unwrap(server) else {
        panic!("a group still holds the server");
    };
    server.stop().await;
}
