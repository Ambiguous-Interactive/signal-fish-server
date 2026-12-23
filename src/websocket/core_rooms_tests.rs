//! Rooms on per-core runtimes, over real sockets (#2128).
//!
//! Each core has a port of its own here, so a test chooses the core that
//! accepts a connection.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use super::core_home::{current_core, CoreId};
use super::{ConnectionHome, CoreThreads, HttpServeTimeouts};
use crate::protocol::{ClientMessage, PlayerId, RoomJoinedPayload, ServerMessage};
use crate::server::{EnhancedGameServer, ServerConfig};

const PATIENCE: Duration = Duration::from_secs(10);

/// A server on per-core runtimes, with one port for each core.
struct CoreServer {
    server: Arc<EnhancedGameServer>,
    addresses: Vec<SocketAddr>,
    ids: Vec<CoreId>,
    runtimes: Vec<Handle>,
    cores: CoreThreads,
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
        let listeners = (0..cores)
            .map(|_| {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
                listener.set_nonblocking(true).expect("non-blocking");
                listener
            })
            .collect::<Vec<_>>();
        let addresses = listeners
            .iter()
            .map(|listener| listener.local_addr().expect("an address"))
            .collect::<Vec<_>>();
        let (shutdown, on_shutdown) = watch::channel(false);
        let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
        let app = super::create_standalone_router("*").with_state(Arc::clone(&server));
        let service = app.into_make_service_with_connect_info::<SocketAddr>();
        let cores = CoreThreads::start(listeners, move |listener| {
            let address = listener.local_addr().expect("an address");
            let core = current_core().expect("a core");
            let _ = started.send((address, (core, Handle::current())));
            let serve = super::serve_with_http_header_deadline(
                listener,
                service.clone(),
                HttpServeTimeouts::production(PATIENCE),
                on_shutdown.clone(),
            );
            async move { Ok(serve.await?) }
        })
        .await
        .expect("the cores start");
        let mut handles = std::collections::HashMap::new();
        while handles.len() < addresses.len() {
            let (address, core) = starts.recv().await.expect("a core");
            handles.insert(address, core);
        }
        let (ids, runtimes) = addresses
            .iter()
            .map(|address| handles[address].clone())
            .unzip();
        Self {
            server,
            addresses,
            ids,
            runtimes,
            cores,
            shutdown,
        }
    }

    /// Connect to the listener of one core.
    async fn connect(&self, core: usize) -> Player {
        let address = self.addresses[core];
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

    /// How often the runtime of a core went to sleep.
    fn parks(&self, core: usize) -> u64 {
        self.runtimes[core].metrics().worker_park_count(0)
    }

    /// Wait until every core sleeps and stays asleep.
    async fn settle(&self) {
        let parks = || {
            (0..self.runtimes.len())
                .map(|core| self.parks(core))
                .collect::<Vec<_>>()
        };
        for _ in 0..100 {
            let before = parks();
            tokio::time::sleep(Duration::from_millis(100)).await;
            if parks() == before {
                return;
            }
        }
        panic!("the cores do not come to rest");
    }

    async fn stop(mut self) {
        self.shutdown.send_replace(true);
        self.cores.served().await.expect("a clean end");
        self.cores.stop().await;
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

    /// The turn of the next game message.
    async fn receive_turn(&mut self) -> Result<u64, u16> {
        loop {
            if let ServerMessage::GameData { data, .. } = self.next().await? {
                return Ok(data["turn"].as_u64().expect("a turn"));
            }
        }
    }
}

/// The reason for per-core runtimes: relaying a message costs no wakeup of
/// another core.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_in_a_two_player_room_wakes_no_other_core() {
    const TURNS: u64 = 200;
    let server = CoreServer::start(2).await;
    let mut host = server.connect(0).await;
    let mut guest = server.connect(1).await;
    let host_id = host.join("CORE01", "host", 2).await.player_id;
    let guest_id = guest.join("CORE01", "guest", 2).await.player_id;
    let core = server.home(host_id).core();
    assert_eq!(server.home(guest_id).core(), core, "one core for the room");
    server.settle().await;

    let (room_before, other_before) = (server.parks(0), server.parks(1));
    for turn in 0..TURNS {
        host.play(turn).await;
        assert_eq!(guest.receive_turn().await, Ok(turn));
        guest.play(turn).await;
        assert_eq!(host.receive_turn().await, Ok(turn));
    }
    assert!(server.parks(0) >= room_before + TURNS, "core 0 relays");
    assert_eq!(server.parks(1), other_before, "core 1 must sleep on");
    drop((host, guest));
    server.stop().await;
}

/// Rooms spread over the cores by their relay work, and spectators and
/// reconnecting players also go to the room's core.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_way_into_a_room_leads_to_its_core() {
    let server = CoreServer::start(2).await;
    let mut players = Vec::new();
    // Two rooms that start on core 0: the second one goes to core 1.
    for room in ["CORE01", "CORE02"] {
        let mut first = server.connect(0).await;
        let mut second = server.connect(0).await;
        let first_joined = first.join(room, "first", 4).await;
        let second_joined = second.join(room, "second", 4).await;
        let core = server.home(first_joined.player_id).core();
        assert_eq!(server.home(second_joined.player_id).core(), core);
        players.push((first, second, second_joined, core));
    }
    assert_ne!(players[0].3, players[1].3, "the rooms share the work");

    for (entered, room) in ["CORE01", "CORE02"].into_iter().enumerate() {
        let (first, second, seat, core) = players.remove(0);
        // A spectator that core 1 - `entered` accepted.
        let mut spectator = server.connect(1 - entered).await;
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

        // The second player loses the connection, and comes back elsewhere.
        drop(second);
        let mut returned = server.connect(1 - entered).await;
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
        drop((first, spectator, returned));
    }
    server.stop().await;
}

/// Connections change the core all the time, more often than their rooms ask
/// for. Every message arrives once and in order, and a drain in the middle
/// closes every connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn players_keep_every_message_while_they_change_cores() {
    const CORES: usize = 4;
    const PAIRS: usize = 12;
    const ROUNDS: usize = 30;
    const TURNS: u64 = 10;
    let server = Arc::new(CoreServer::start(CORES).await);
    let pairs = (0..PAIRS)
        .map(|pair| {
            let server = Arc::clone(&server);
            tokio::spawn(async move {
                let mut host = server.connect(pair % CORES).await;
                let mut guest = server.connect((pair + 1) % CORES).await;
                let mut homes = Vec::new();
                for round in 0..ROUNDS {
                    let room = format!("P{pair:02}R{round:02}");
                    let host_id = host.join(&room, "host", 2).await.player_id;
                    let guest_id = guest.join(&room, "guest", 2).await.player_id;
                    homes = vec![server.home(host_id), server.home(guest_id)];
                    assert_eq!(homes[0].core(), homes[1].core(), "{room}");
                    for (turn, step) in (0..TURNS).zip(pair + round..) {
                        host.play(turn).await;
                        guest.play(turn).await;
                        homes[step % 2].move_to(server.ids[step % CORES]);
                    }
                    for turn in 0..TURNS {
                        assert_eq!(guest.receive_turn().await, Ok(turn), "{room}");
                        assert_eq!(host.receive_turn().await, Ok(turn), "{room}");
                    }
                    host.send(&ClientMessage::LeaveRoom).await;
                    guest.send(&ClientMessage::LeaveRoom).await;
                    for player in [&mut host, &mut guest] {
                        while !matches!(player.next().await, Ok(ServerMessage::RoomLeft)) {}
                    }
                }
                ([host, guest], homes)
            })
        })
        .collect::<Vec<_>>();
    let (mut players, mut homes) = (Vec::new(), Vec::new());
    for pair in pairs {
        let (pair_players, pair_homes) = pair.await.expect("a pair");
        players.extend(pair_players);
        homes.extend(pair_homes);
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
                    let core = ids[(index + pass) % CORES];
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
        while moves.load(Ordering::Relaxed) <= 4 * PAIRS {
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
        panic!("a pair still holds the server");
    };
    server.stop().await;
}
