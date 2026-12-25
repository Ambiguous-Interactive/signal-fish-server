use crate::config::{
    CoordinationConfig, MetricsConfig, ProtocolConfig, RelayTypeConfig, SessionConfig,
    TransportSecurityConfig, TurnConfig,
};
use crate::coordination::RoomOperationCoordinatorTrait;
use crate::database::DatabaseConfig;
use crate::protocol::{
    ClientMessage, ErrorCode, LobbyState, PlayerId, PlayerInfo, ServerMessage, Topology, Transport,
};
use crate::server::{EnhancedGameServer, NegotiatedProtocol, ServerConfig};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};

/// Allocate a unique loopback address per registered client so tests never
/// collide on the same `SocketAddr` (mirrors `signaling_tests`).
static PORT: AtomicU16 = AtomicU16::new(49000);

fn next_addr() -> SocketAddr {
    let port = PORT.fetch_add(1, Ordering::Relaxed);
    format!("127.0.0.1:{port}").parse().expect("valid addr")
}

async fn create_test_server() -> Arc<EnhancedGameServer> {
    create_test_server_with_session(SessionConfig::default()).await
}

/// Build a server with the given session policy, so the finalize path can
/// resolve to a non-relay plan and emit real `SessionPlan`s.
async fn create_test_server_with_session(session: SessionConfig) -> Arc<EnhancedGameServer> {
    EnhancedGameServer::new(
        ServerConfig::default(),
        ProtocolConfig::default(),
        RelayTypeConfig::default(),
        session,
        TurnConfig::default(),
        DatabaseConfig::InMemory,
        MetricsConfig::default(),
        CoordinationConfig::default(),
        TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("failed to construct test server")
}

/// Register a client and return its id plus the receiving half of its channel.
async fn register_client(
    server: &EnhancedGameServer,
) -> (PlayerId, mpsc::Receiver<Arc<ServerMessage>>) {
    let (sender, receiver) = mpsc::channel(16);
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            next_addr(),
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");
    (player_id, receiver)
}

/// A mesh-preferring session config (STUN-less), so an all-v3+webrtc room
/// finalizes to `mesh + webrtc` and emits one `SessionPlan` per member.
fn mesh_session_config() -> SessionConfig {
    SessionConfig {
        default_topology: Topology::Mesh,
        ..SessionConfig::default()
    }
}

/// A v3 client supporting WebRTC and the mesh topology.
fn v3_webrtc() -> NegotiatedProtocol {
    NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::WebRtc],
        topologies: vec![Topology::Relay, Topology::Mesh],
    }
}

fn player_info(id: PlayerId, name: &str) -> PlayerInfo {
    PlayerInfo {
        id,
        name: name.to_string(),
        is_authority: false,
        is_ready: false,
        connected_at: Some(jiff::Timestamp::now()),
        connection_info: None,
        epoch: None,
        seq: None,
        sender_index: None,
        region_id: "region-a".to_string(),
        game_data_codecs: None,
        game_data_format: None,
    }
}

/// Receive the next message or fail if none arrives promptly.
async fn recv(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) -> Arc<ServerMessage> {
    timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("channel still open")
        .expect("message present")
}

/// Drain every message already queued for a receiver (used to skip join/lobby
/// traffic that is not the subject of a test).
///
/// Every operation these tests drain after is fully awaited, so the frames are
/// already enqueued: draining what is present is deterministic, where waiting on
/// a silence window would be a wall-clock heuristic.
fn drain_pending(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) {
    loop {
        match receiver.try_recv() {
            Ok(_) => {}
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected) => {
                return;
            }
        }
    }
}

/// Assert that no message is pending within a short window.
async fn assert_silent(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) {
    match timeout(Duration::from_millis(100), receiver.recv()).await {
        Err(_) => {}
        Ok(Some(message)) => panic!("expected no message to be delivered, got {message:?}"),
        Ok(None) => panic!("channel closed while checking for silence"),
    }
}

/// Expect the next message to be a `LobbyStateChanged` with the given
/// `all_ready` flag.
async fn expect_lobby_state_changed(
    receiver: &mut mpsc::Receiver<Arc<ServerMessage>>,
    expect_all_ready: bool,
    who: &str,
) {
    match recv(receiver).await.as_ref() {
        ServerMessage::LobbyStateChanged { all_ready, .. } => {
            assert_eq!(
                *all_ready, expect_all_ready,
                "{who} saw an unexpected all_ready flag"
            );
        }
        other => panic!("{who} expected LobbyStateChanged, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn handle_player_ready_without_room_returns_not_in_room_error() {
    let server = create_test_server().await;
    let (player_id, mut receiver) = register_client(&server).await;

    server.handle_player_ready(&player_id).await;

    let response = recv(&mut receiver).await;

    match response.as_ref() {
        ServerMessage::Error { error_code, .. } => {
            assert_eq!(
                *error_code,
                Some(ErrorCode::NotInRoom),
                "ready handler should emit NotInRoom error when player lacks assignment"
            );
        }
        other => panic!("unexpected response from handle_player_ready: {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn handle_player_ready_with_missing_room_returns_room_not_found_error() {
    // Regression guard for error-code classification: a player assigned to a
    // room that no longer exists in storage is an infrastructure/lookup failure,
    // NOT the `Finalized` business rejection. It must surface as
    // `ROOM_NOT_FOUND` — never `INVALID_ROOM_STATE` (which would mislead clients
    // into treating a transient lookup miss as "the game already started").
    let server = create_test_server().await;
    let (player_id, mut receiver) = register_client(&server).await;

    // Assign the client to a room id that was never persisted.
    let ghost_room: crate::protocol::RoomId = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&player_id, ghost_room)
        .await;

    server.handle_player_ready(&player_id).await;

    match recv(&mut receiver).await.as_ref() {
        ServerMessage::Error { error_code, .. } => {
            assert_eq!(
                *error_code,
                Some(ErrorCode::RoomNotFound),
                "a missing room must map to ROOM_NOT_FOUND, not INVALID_ROOM_STATE"
            );
        }
        other => panic!("unexpected response from handle_player_ready: {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn prune_ready_players_drops_only_dead_rooms() {
    // The all-paths leak backstop: the maintenance sweep removes coordinator
    // ready entries whose room no longer exists in storage (e.g. rooms reaped by
    // `cleanup_expired_rooms`, which reports no ids) and keeps live rooms' entries.
    let server = create_test_server().await;
    let (live_player, _live_rx) = register_client(&server).await;
    let (dead_player, _dead_rx) = register_client(&server).await;

    let make_room = |name: &str, creator: PlayerId| {
        let name = name.to_string();
        let database = std::sync::Arc::clone(&server.database);
        async move {
            database
                .create_room(
                    name,
                    None,
                    2,
                    true,
                    creator,
                    "udp".to_string(),
                    "region-a".to_string(),
                    None,
                )
                .await
                .expect("room creation succeeds")
        }
    };

    let live_room = make_room("prune-ready-live", live_player).await;
    let dead_room = make_room("prune-ready-dead", dead_player).await;

    // Give each room a coordinator ready entry, then delete the dead room from
    // storage so its entry is orphaned (a room-removal path that bypasses the
    // per-room empty-cleanup clear). Each client is routed to its room first so
    // the toggle's membership gate accepts it.
    for (room_id, player_id) in [(live_room.id, live_player), (dead_room.id, dead_player)] {
        server
            .connection_manager
            .assign_client_to_room(&player_id, room_id)
            .await;
        server
            .room_coordinator
            .handle_player_ready(&room_id, &player_id, None)
            .await
            .expect("ready toggle on routed member");
    }
    assert!(
        server
            .database
            .delete_room(&dead_room.id)
            .await
            .expect("delete dead room"),
        "dead room should have existed before deletion"
    );

    let before = server.room_coordinator.ready_player_room_ids().await;
    assert!(before.contains(&live_room.id) && before.contains(&dead_room.id));

    let database = server
        .database
        .as_any()
        .downcast_ref::<crate::database::InMemoryDatabase>()
        .unwrap();
    database.fail_get_room_by_id_for_test(true);
    assert_eq!(server.prune_ready_players().await, 0);
    let retained = server.room_coordinator.ready_player_room_ids().await;
    assert!(retained.contains(&live_room.id) && retained.contains(&dead_room.id));
    database.fail_get_room_by_id_for_test(false);
    database.reset_get_room_by_id_calls_for_test();
    let removed = server.prune_ready_players().await;
    assert_eq!(
        database.get_room_by_id_calls_for_test(),
        1,
        "one storage snapshot must cover every ready room"
    );
    assert_eq!(removed, 1, "exactly the dead room's ready entry is pruned");

    let after = server.room_coordinator.ready_player_room_ids().await;
    assert!(
        after.contains(&live_room.id),
        "live room entry must be retained"
    );
    assert!(
        !after.contains(&dead_room.id),
        "dead room entry must be pruned"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn prune_sender_indexes_drops_only_dead_rooms() {
    // Compact sender-index counters (#2049) live per room. The maintenance
    // sweep removes the counter of a room that storage no longer holds, keeps
    // a live room's counter, and keeps both on a storage error.
    let server = create_test_server().await;
    let (live_player, _live_rx) = register_client(&server).await;
    let (dead_player, _dead_rx) = register_client(&server).await;
    let mut rooms = Vec::new();
    for (name, creator) in [
        ("prune-index-live", live_player),
        ("prune-index-dead", dead_player),
    ] {
        let room = server
            .database
            .create_room(
                name.to_string(),
                None,
                2,
                true,
                creator,
                "udp".to_string(),
                "region-a".to_string(),
                None,
            )
            .await
            .expect("room creation succeeds");
        server
            .connection_manager
            .assign_client_to_room(&creator, room.id)
            .await;
        rooms.push(room.id);
    }
    let (live_room, dead_room) = (rooms[0], rooms[1]);
    assert!(server
        .database
        .delete_room(&dead_room)
        .await
        .expect("delete dead room"));
    let indexed = |room: &crate::protocol::RoomId| {
        server
            .connection_manager
            .sender_index_room_ids()
            .contains(room)
    };
    assert!(indexed(&live_room) && indexed(&dead_room));

    let database = server
        .database
        .as_any()
        .downcast_ref::<crate::database::InMemoryDatabase>()
        .unwrap();
    database.fail_get_room_by_id_for_test(true);
    assert_eq!(server.prune_sender_indexes().await, 0);
    assert!(indexed(&live_room) && indexed(&dead_room));
    database.fail_get_room_by_id_for_test(false);

    assert_eq!(server.prune_sender_indexes().await, 1);
    assert!(indexed(&live_room), "live room counter must be retained");
    assert!(!indexed(&dead_room), "dead room counter must be pruned");
    assert_eq!(server.prune_sender_indexes().await, 0);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn handle_player_ready_after_finalize_returns_invalid_room_state_error() {
    // Finalized is terminal for ready toggles: drive the REAL finalize flow (a
    // full room enters the lobby, every member toggles ready through
    // `handle_player_ready`, the coordinator persists `Finalized` and
    // broadcasts `GameStarting`, and the server emits the v3 `SessionPlan`s),
    // then toggle `PlayerReady` once more. The toggling player must receive
    // exactly `Error { error_code: INVALID_ROOM_STATE }` — with NO
    // `LobbyStateChanged` and NO second `GameStarting`/`SessionPlan` to anyone
    // — and the stored room must stay `Finalized`.
    let server = create_test_server_with_session(mesh_session_config()).await;
    let (player_a, mut rx_a) = register_client(&server).await;
    let (player_b, mut rx_b) = register_client(&server).await;
    server.set_client_protocol(&player_a, v3_webrtc());
    server.set_client_protocol(&player_b, v3_webrtc());

    // A 2-seat room holding both players, transitioned to the lobby so ready
    // toggles are accepted.
    let room = server
        .database
        .create_room(
            "post-finalize-ready-game".to_string(),
            None,
            2,
            true,
            player_a,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    assert!(server
        .database
        .add_player_to_room(&room.id, player_info(player_b, "PlayerB"))
        .await
        .expect("adding second player succeeds"));
    server
        .database
        .transition_room_to_lobby(&room.id)
        .await
        .expect("lobby transition succeeds");
    for id in [&player_a, &player_b] {
        server
            .connection_manager
            .assign_client_to_room(id, room.id)
            .await;
    }

    // Real finalize flow: ready toggles broadcast lobby updates but NEVER start
    // the game on their own. The first toggle is a non-final update...
    server.handle_player_ready(&player_a).await;
    for (rx, who) in [(&mut rx_a, "player_a"), (&mut rx_b, "player_b")] {
        expect_lobby_state_changed(rx, false, who).await;
    }
    // ...the second toggle makes every player ready (`all_ready: true`) but the
    // game still does not start — no GameStarting/SessionPlan yet.
    server.handle_player_ready(&player_b).await;
    for (rx, who) in [(&mut rx_a, "player_a"), (&mut rx_b, "player_b")] {
        expect_lobby_state_changed(rx, true, who).await;
    }
    // An explicit StartGame finalizes: GameStarting, then the per-recipient mesh
    // SessionPlan (both members are v3+webrtc). No authority is set, so any
    // member may start.
    server.handle_start_game(&player_a).await;
    for (rx, who) in [(&mut rx_a, "player_a"), (&mut rx_b, "player_b")] {
        match recv(rx).await.as_ref() {
            ServerMessage::GameStarting { .. } => {}
            other => panic!("{who} expected GameStarting, got {other:?}"),
        }
        match recv(rx).await.as_ref() {
            ServerMessage::SessionPlan(plan) => {
                assert_eq!(plan.topology, Topology::Mesh);
                assert_eq!(plan.transport, Transport::WebRtc);
            }
            other => panic!("{who} expected SessionPlan after GameStarting, got {other:?}"),
        }
    }
    let stored = server
        .database
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup")
        .expect("room exists");
    assert_eq!(
        stored.lobby_state,
        LobbyState::Finalized,
        "the real ready flow must persist the finalized lobby state"
    );

    // The post-finalize toggle is rejected with INVALID_ROOM_STATE...
    server.handle_player_ready(&player_a).await;
    match recv(&mut rx_a).await.as_ref() {
        ServerMessage::Error {
            error_code,
            message,
        } => {
            assert_eq!(
                *error_code,
                Some(ErrorCode::InvalidRoomState),
                "post-finalize ready toggles must be rejected with INVALID_ROOM_STATE"
            );
            assert!(
                message.contains("already started"),
                "the rejection should explain the game already started: {message}"
            );
        }
        other => panic!("expected Error after a post-finalize ready toggle, got {other:?}"),
    }

    // ...and mutates nothing: no LobbyStateChanged, no second GameStarting or
    // SessionPlan, to either member; the room stays Finalized.
    assert_silent(&mut rx_a).await;
    assert_silent(&mut rx_b).await;
    let after = server
        .database
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup")
        .expect("room exists");
    assert_eq!(
        after.lobby_state,
        LobbyState::Finalized,
        "a rejected ready toggle must not regress the finalized room"
    );
}

/// The coordinator's `StartGameOutcome` rejections must reach the wire with
/// their exact, distinct `ErrorCode`s through
/// [`EnhancedGameServer::handle_start_game`] — `NotReady` =>
/// `GAME_START_NOT_READY`, `Forbidden` => `GAME_START_FORBIDDEN`,
/// `AlreadyStarted` => `INVALID_ROOM_STATE` — each with no state mutation and
/// no traffic to any other member.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn start_game_rejections_map_to_exact_wire_error_codes() {
    let server = create_test_server().await;

    // NotReady: an open lobby with an unready member rejects the start.
    let (player_a, mut rx_a) = register_client(&server).await;
    let (player_b, mut rx_b) = register_client(&server).await;
    server
        .handle_join_room(
            &player_a,
            "start-not-ready".to_string(),
            None,
            "PlayerA".to_string(),
            Some(4),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    let room_code = match recv(&mut rx_a).await.as_ref() {
        ServerMessage::RoomJoined(payload) => payload.room_code.clone(),
        other => panic!("player_a expected RoomJoined, got {other:?}"),
    };
    server
        .handle_join_room(
            &player_b,
            "start-not-ready".to_string(),
            Some(room_code),
            "PlayerB".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    match recv(&mut rx_b).await.as_ref() {
        ServerMessage::RoomJoined(_) => {}
        other => panic!("player_b expected RoomJoined, got {other:?}"),
    }
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);
    server.handle_player_ready(&player_a).await;
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);

    server.handle_start_game(&player_a).await;
    match recv(&mut rx_a).await.as_ref() {
        ServerMessage::Error { error_code, .. } => {
            assert_eq!(
                *error_code,
                Some(ErrorCode::GameStartNotReady),
                "a start with an unready member must be GAME_START_NOT_READY"
            );
        }
        other => panic!("expected NotReady rejection, got {other:?}"),
    }
    assert_silent(&mut rx_b).await;
    let not_ready_room_id = server.get_client_room(&player_a).await.expect("room");
    assert_eq!(
        server
            .database
            .get_room_by_id(&not_ready_room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .lobby_state,
        LobbyState::Lobby,
        "a NotReady rejection must not mutate the room"
    );

    // Forbidden: an authority-designated, all-ready room rejects a
    // non-authority sender.
    let (owner, mut rx_owner) = register_client(&server).await;
    let (member, mut rx_member) = register_client(&server).await;
    server
        .handle_join_room(
            &owner,
            "start-forbidden".to_string(),
            None,
            "Owner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let authority_code = match recv(&mut rx_owner).await.as_ref() {
        ServerMessage::RoomJoined(payload) => payload.room_code.clone(),
        other => panic!("owner expected RoomJoined, got {other:?}"),
    };
    server
        .handle_join_room(
            &member,
            "start-forbidden".to_string(),
            Some(authority_code),
            "Member".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    match recv(&mut rx_member).await.as_ref() {
        ServerMessage::RoomJoined(_) => {}
        other => panic!("member expected RoomJoined, got {other:?}"),
    }
    drain_pending(&mut rx_owner);
    drain_pending(&mut rx_member);
    server.handle_player_ready(&owner).await;
    server.handle_player_ready(&member).await;
    drain_pending(&mut rx_owner);
    drain_pending(&mut rx_member);

    server.handle_start_game(&member).await;
    match recv(&mut rx_member).await.as_ref() {
        ServerMessage::Error { error_code, .. } => {
            assert_eq!(
                *error_code,
                Some(ErrorCode::GameStartForbidden),
                "a non-authority start must be GAME_START_FORBIDDEN"
            );
        }
        other => panic!("expected Forbidden rejection, got {other:?}"),
    }
    assert_silent(&mut rx_owner).await;
    let forbidden_room_id = server.get_client_room(&owner).await.expect("room");
    assert_eq!(
        server
            .database
            .get_room_by_id(&forbidden_room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .lobby_state,
        LobbyState::Lobby,
        "a Forbidden rejection must not mutate the room"
    );

    // AlreadyStarted: the authority's start succeeds; the next start is
    // INVALID_ROOM_STATE.
    server.handle_start_game(&owner).await;
    for (rx, who) in [(&mut rx_owner, "owner"), (&mut rx_member, "member")] {
        match recv(rx).await.as_ref() {
            ServerMessage::GameStarting { .. } => {}
            other => panic!("{who} expected GameStarting, got {other:?}"),
        }
    }
    server.handle_start_game(&member).await;
    match recv(&mut rx_member).await.as_ref() {
        ServerMessage::Error { error_code, .. } => {
            assert_eq!(
                *error_code,
                Some(ErrorCode::InvalidRoomState),
                "a start on a finalized room must be INVALID_ROOM_STATE"
            );
        }
        other => panic!("expected AlreadyStarted rejection, got {other:?}"),
    }
    assert_silent(&mut rx_owner).await;
    assert_eq!(
        server
            .database
            .get_room_by_id(&forbidden_room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .lobby_state,
        LobbyState::Finalized,
        "an AlreadyStarted rejection must not regress the finalized room"
    );
}

/// Pin of the documented `all_ready` semantics (issue #447 F1, decision b):
/// `LobbyStateChanged` fires on readiness toggles only. A later join — always
/// unready — emits `PlayerJoined` with NO corrective broadcast, so peers'
/// cached `all_ready: true` goes stale while the authoritative `StartGame`
/// gate rejects with `GAME_START_NOT_READY`. The next real toggle restores an
/// `all_ready: true` that a retrying client can start on.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn join_breaks_cached_all_ready_without_a_corrective_broadcast() {
    let server = create_test_server().await;
    let (player_a, mut rx_a) = register_client(&server).await;
    let (player_b, mut rx_b) = register_client(&server).await;
    let (latecomer, mut rx_late) = register_client(&server).await;

    server
        .handle_join_room(
            &player_a,
            "all-ready-staleness".to_string(),
            None,
            "PlayerA".to_string(),
            Some(4),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    let room_code = match recv(&mut rx_a).await.as_ref() {
        ServerMessage::RoomJoined(payload) => payload.room_code.clone(),
        other => panic!("player_a expected RoomJoined, got {other:?}"),
    };
    let latecomer_code = room_code.clone();
    server
        .handle_join_room(
            &player_b,
            "all-ready-staleness".to_string(),
            Some(room_code),
            "PlayerB".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    match recv(&mut rx_b).await.as_ref() {
        ServerMessage::RoomJoined(_) => {}
        other => panic!("player_b expected RoomJoined, got {other:?}"),
    }
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);

    server.handle_player_ready(&player_a).await;
    for (rx, who) in [(&mut rx_a, "player_a"), (&mut rx_b, "player_b")] {
        expect_lobby_state_changed(rx, false, who).await;
    }
    server.handle_player_ready(&player_b).await;
    for (rx, who) in [(&mut rx_a, "player_a"), (&mut rx_b, "player_b")] {
        expect_lobby_state_changed(rx, true, who).await;
    }

    // The latecomer joins the still-open lobby: the incumbents' next (and
    // only) frame is `PlayerJoined` — no corrective `LobbyStateChanged`.
    server
        .handle_join_room(
            &latecomer,
            "all-ready-staleness".to_string(),
            Some(latecomer_code),
            "Latecomer".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    match recv(&mut rx_late).await.as_ref() {
        ServerMessage::RoomJoined(payload) => {
            let mut ready = payload.ready_players.clone();
            ready.sort_unstable();
            let mut expected_ready = vec![player_a, player_b];
            expected_ready.sort_unstable();
            assert_eq!(
                ready, expected_ready,
                "the joiner's snapshot shows the two ready incumbents: {:?}",
                payload.ready_players
            );
            assert_eq!(
                payload.current_players.len(),
                3,
                "the joiner's snapshot shows three current members"
            );
        }
        other => panic!("latecomer expected RoomJoined, got {other:?}"),
    }
    for (rx, who) in [(&mut rx_a, "player_a"), (&mut rx_b, "player_b")] {
        match recv(rx).await.as_ref() {
            ServerMessage::PlayerJoined { player } => {
                assert_eq!(player.id, latecomer);
            }
            other => panic!("{who} expected PlayerJoined, got {other:?}"),
        }
        assert_silent(rx).await;
    }

    // The cached `all_ready: true` is stale: the authoritative gate rejects.
    server.handle_start_game(&player_a).await;
    match recv(&mut rx_a).await.as_ref() {
        ServerMessage::Error {
            error_code,
            message,
        } => {
            assert_eq!(*error_code, Some(ErrorCode::GameStartNotReady));
            assert!(
                message.contains("ready"),
                "rejection explains why: {message}"
            );
        }
        other => panic!("expected GAME_START_NOT_READY after the late join, got {other:?}"),
    }
    assert_silent(&mut rx_b).await;
    assert_silent(&mut rx_late).await;

    // The latecomer's toggle is a real readiness change: everyone — including
    // the joiner — sees `all_ready: true` again.
    server.handle_player_ready(&latecomer).await;
    for (rx, who) in [
        (&mut rx_a, "player_a"),
        (&mut rx_b, "player_b"),
        (&mut rx_late, "latecomer"),
    ] {
        expect_lobby_state_changed(rx, true, who).await;
    }
    // ...but the latecomer un-readies immediately (a second real toggle):
    // readiness is whole again only after it leaves, so a retried start is
    // rejected once more.
    server.handle_player_ready(&latecomer).await;
    for (rx, who) in [
        (&mut rx_a, "player_a"),
        (&mut rx_b, "player_b"),
        (&mut rx_late, "latecomer"),
    ] {
        expect_lobby_state_changed(rx, false, who).await;
    }
    server.handle_start_game(&player_a).await;
    match recv(&mut rx_a).await.as_ref() {
        ServerMessage::Error { error_code, .. } => {
            assert_eq!(*error_code, Some(ErrorCode::GameStartNotReady));
        }
        other => panic!("expected GAME_START_NOT_READY after the un-ready, got {other:?}"),
    }
    assert_silent(&mut rx_b).await;
    assert_silent(&mut rx_late).await;

    // The unready latecomer leaves instead of readying: no readiness
    // broadcast fires (departures are not toggles), yet the authoritative
    // gate is whole again — a retried start finalizes the lobby.
    server.leave_room(&latecomer).await;
    match recv(&mut rx_late).await.as_ref() {
        ServerMessage::RoomLeft => {}
        other => panic!("latecomer expected RoomLeft, got {other:?}"),
    }
    for rx in [&mut rx_a, &mut rx_b] {
        match recv(rx).await.as_ref() {
            ServerMessage::PlayerLeft { .. } => {}
            other => panic!("incumbent expected PlayerLeft, got {other:?}"),
        }
        assert_silent(rx).await;
    }
    server.handle_start_game(&player_a).await;
    for (rx, who) in [(&mut rx_a, "player_a"), (&mut rx_b, "player_b")] {
        match recv(rx).await.as_ref() {
            ServerMessage::GameStarting { .. } => {}
            other => panic!("{who} expected GameStarting, got {other:?}"),
        }
    }
    assert_silent(&mut rx_late).await;
}

/// Old-generation room operations must be silent no-ops after a reconnect
/// reclaim: the reclaim renames the transient incarnation's lifecycle to the
/// restored identity, so an in-flight `PlayerReady`/`StartGame` parked on that
/// lifecycle belongs to a generation that no longer exists. The fence
/// (`ready_state.rs`) must return without emitting anything — notably without
/// the `NotInRoom` error an unfenced handler would send — and without mutating
/// readiness or the room.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn stale_generation_ready_and_start_game_are_silent_noops_after_reclaim() {
    let server = create_test_server().await;
    let (player_a, mut rx_a) = register_client(&server).await;
    let (player_b, mut rx_b) = register_client(&server).await;
    server
        .handle_join_room(
            &player_a,
            "stale-generation-fence".to_string(),
            None,
            "PlayerA".to_string(),
            Some(4),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    let (room_id, room_code) = match recv(&mut rx_a).await.as_ref() {
        ServerMessage::RoomJoined(payload) => (payload.room_id, payload.room_code.clone()),
        other => panic!("player_a expected RoomJoined, got {other:?}"),
    };
    server
        .handle_join_room(
            &player_b,
            "stale-generation-fence".to_string(),
            Some(room_code),
            "PlayerB".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    match recv(&mut rx_b).await.as_ref() {
        ServerMessage::RoomJoined(_) => {}
        other => panic!("player_b expected RoomJoined, got {other:?}"),
    }
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);
    server.handle_player_ready(&player_a).await;
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);
    assert!(server
        .room_coordinator
        .current_ready_players(&room_id)
        .await
        .contains(&player_a));
    let ready_before = server
        .room_coordinator
        .current_ready_players(&room_id)
        .await;

    // Player A's connection drops; a transient incarnation connects and is
    // about to be reclaimed as the restored identity.
    server.connection_manager.remove_client(&player_a);
    let (transient, mut rx_transient) = register_client(&server).await;

    // Two stale in-flight operations for the transient incarnation park on its
    // lifecycle gate (the handler fetches the lifecycle, then takes the gate).
    let lifecycle = server
        .connection_manager
        .client_lifecycle(&transient)
        .expect("transient incarnation has a lifecycle");
    let _parked_gate = lifecycle.lock().await;
    let ready_task = {
        let server = Arc::clone(&server);
        async move { server.handle_player_ready(&transient).await }
    };
    let start_task = {
        let server = Arc::clone(&server);
        async move { server.handle_start_game(&transient).await }
    };
    let (mut ready_task, mut start_task) = (tokio::spawn(ready_task), tokio::spawn(start_task));
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    // The reclaim renames the parked lifecycle to the restored identity. The
    // epoch mirrors production's `last_epoch + 1` from the surviving
    // reconnection record (nothing here reads game-data stamps).
    match server
        .connection_manager
        .reassign_connection(&transient, &player_a, room_id, 1)
    {
        crate::server::connection_manager::ReassignmentOutcome::Reassigned(_) => {}
        other => panic!("reconnect reclaim succeeds, got {other:?}"),
    }
    drop(_parked_gate);
    tokio::time::timeout(Duration::from_secs(1), &mut ready_task)
        .await
        .expect("stale ready handler completes")
        .expect("stale ready handler does not panic");
    tokio::time::timeout(Duration::from_secs(1), &mut start_task)
        .await
        .expect("stale start handler completes")
        .expect("stale start handler does not panic");

    // The fenced handlers stayed silent: no error frame to the restored
    // connection, its incumbent, or anyone else.
    assert_silent(&mut rx_transient).await;
    assert_silent(&mut rx_b).await;

    // A start attempt for the departed incarnation id finds no lifecycle at
    // all and is equally silent.
    server.handle_start_game(&transient).await;
    assert_silent(&mut rx_transient).await;

    // Nothing mutated: A's readiness is intact and its room assignment was
    // restored by the reclaim.
    assert_eq!(
        server
            .room_coordinator
            .current_ready_players(&room_id)
            .await,
        ready_before,
        "a stale-generation operation must not mutate readiness"
    );
    assert_eq!(
        server.get_client_room(&player_a).await,
        Some(room_id),
        "the reclaim restores the room assignment"
    );
}

/// Readiness belongs to a membership, not to a player id. A member who leaves
/// and joins again is a new, unready member: resurrecting the previous
/// readiness would both invert their next toggle and let the remaining members
/// reach `all_ready` (and therefore `StartGame`) without them.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn rejoining_a_room_does_not_restore_stale_readiness() {
    let server = create_test_server().await;
    let (player_a, mut rx_a) = register_client(&server).await;
    let (player_b, mut rx_b) = register_client(&server).await;

    server
        .handle_join_room(
            &player_a,
            "ready-rejoin-game".to_string(),
            None,
            "PlayerA".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let (room_id, room_code) = match recv(&mut rx_a).await.as_ref() {
        ServerMessage::RoomJoined(payload) => (payload.room_id, payload.room_code.clone()),
        other => panic!("player_a expected RoomJoined, got {other:?}"),
    };
    server
        .handle_join_room(
            &player_b,
            "ready-rejoin-game".to_string(),
            Some(room_code.clone()),
            "PlayerB".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    match recv(&mut rx_b).await.as_ref() {
        ServerMessage::RoomJoined(_) => {}
        other => panic!("player_b expected RoomJoined, got {other:?}"),
    }
    // The second join fills the lobby: drain the join/lobby traffic both members
    // observe before the readiness sequence under test.
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);
    assert_eq!(
        server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .lobby_state,
        LobbyState::Lobby,
        "fixture precondition: the room accepts ready toggles"
    );

    // A readies, then leaves the room entirely.
    server.handle_player_ready(&player_a).await;
    for (rx, who) in [(&mut rx_a, "player_a"), (&mut rx_b, "player_b")] {
        expect_lobby_state_changed(rx, false, who).await;
    }
    server.leave_room(&player_a).await;
    match recv(&mut rx_a).await.as_ref() {
        ServerMessage::RoomLeft => {}
        other => panic!("player_a expected RoomLeft, got {other:?}"),
    }
    match recv(&mut rx_b).await.as_ref() {
        ServerMessage::PlayerLeft { .. } => {}
        other => panic!("player_b expected PlayerLeft, got {other:?}"),
    }
    // The departing member created the room, so the departure also clears the
    // authority role. That contract belongs to `room_service_tests`; drain it
    // here so a regression there cannot masquerade as a readiness failure.
    drain_pending(&mut rx_b);

    // A joins the same room again: a fresh membership starts unready.
    server
        .handle_join_room(
            &player_a,
            "ready-rejoin-game".to_string(),
            Some(room_code),
            "PlayerA".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    match recv(&mut rx_a).await.as_ref() {
        ServerMessage::RoomJoined(payload) => {
            assert_eq!(
                payload.room_id, room_id,
                "the rejoin must land in the original room"
            );
            assert!(
                payload.ready_players.is_empty(),
                "a rejoining member must not be reported ready: {:?}",
                payload.ready_players
            );
            let rejoined = payload
                .current_players
                .iter()
                .find(|player| player.id == player_a)
                .expect("the rejoining member is present");
            assert!(
                !rejoined.is_ready,
                "a rejoining member's snapshot must show them unready"
            );
        }
        other => panic!("player_a expected RoomJoined on rejoin, got {other:?}"),
    }
    match recv(&mut rx_b).await.as_ref() {
        ServerMessage::PlayerJoined { .. } => {}
        other => panic!("player_b expected PlayerJoined on rejoin, got {other:?}"),
    }

    // B is now the only ready member, so the room is NOT all-ready.
    server.handle_player_ready(&player_b).await;
    for (rx, who) in [(&mut rx_a, "player_a"), (&mut rx_b, "player_b")] {
        expect_lobby_state_changed(rx, false, who).await;
    }
}

/// A member that reconnects into a running game is still one of the members
/// that started it. Removal prunes the departing id from the finalized room's
/// ready list, so the restored membership carries the only surviving evidence —
/// and readiness cannot be re-established by hand, because a finalized room
/// rejects `PlayerReady`.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnecting_into_a_finalized_room_restores_that_members_readiness() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let (player_a, mut rx_a) = register_client(&server).await;
    let (player_b, mut rx_b) = register_client(&server).await;
    let (returning, mut returning_rx) = register_client(&server).await;
    for player in [player_a, player_b, returning] {
        server.set_client_protocol(&player, v3_webrtc());
    }

    server
        .handle_join_room(
            &player_a,
            "finalized-reconnect".to_string(),
            Some("FINAL2".to_string()),
            "PlayerA".to_string(),
            Some(2),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    server
        .handle_join_room(
            &player_b,
            "finalized-reconnect".to_string(),
            Some("FINAL2".to_string()),
            "PlayerB".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);
    server.handle_player_ready(&player_a).await;
    server.handle_player_ready(&player_b).await;
    server.handle_start_game(&player_a).await;
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);

    let room_id = server
        .get_client_room(&player_b)
        .await
        .expect("member has a room");
    let player_b_info = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .players
        .get(&player_b)
        .cloned()
        .expect("member is stored");
    assert!(
        player_b_info.is_ready,
        "premise: finalization marks every member of the started game ready in \
         the record the disconnect capture reads"
    );
    let manager = server.reconnection_manager().expect("reconnection enabled");
    let token = manager
        .register_disconnection(
            player_b,
            room_id,
            false,
            Some(player_b_info),
            server
                .connection_manager
                .game_data_epoch(&player_b)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &player_b)
        .await
        .expect("remove disconnected member")
        .expect("member was present");
    server.connection_manager.remove_client(&player_b);
    server
        .message_coordinator
        .unregister_local_client(&player_b)
        .await
        .expect("unroute disconnected member");

    assert!(
        server
            .handle_reconnect(&returning, &player_b, &room_id, &token)
            .await
    );

    match recv(&mut returning_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => {
            assert!(
                payload.ready_players.contains(&player_b),
                "the restored member is one of the members that started the game: {:?}",
                payload.ready_players
            );
            let restored = payload
                .current_players
                .iter()
                .find(|player| player.id == player_b)
                .expect("the restored member is in its own snapshot");
            assert!(
                restored.is_ready,
                "a member of a running game is not unready: {:?}",
                payload.current_players
            );
        }
        other => panic!("expected Reconnected, got {other:?}"),
    }
}

/// Finalization moves readiness: the coordinator's entry is dropped and the
/// final set is written into the room record. A snapshot taken after the game
/// starts must read the record, or every member of a running game is reported
/// unready — the state a spectator joining a live game sees.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn snapshots_of_a_finalized_room_report_its_final_readiness() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let (player_a, mut rx_a) = register_client(&server).await;
    let (player_b, mut rx_b) = register_client(&server).await;
    let (observer, mut observer_rx) = register_client(&server).await;
    for player in [player_a, player_b] {
        server.set_client_protocol(&player, v3_webrtc());
    }

    server
        .handle_join_room(
            &player_a,
            "finalized-spectate".to_string(),
            Some("FINAL1".to_string()),
            "PlayerA".to_string(),
            Some(2),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    server
        .handle_join_room(
            &player_b,
            "finalized-spectate".to_string(),
            Some("FINAL1".to_string()),
            "PlayerB".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);

    server.handle_player_ready(&player_a).await;
    server.handle_player_ready(&player_b).await;
    server.handle_start_game(&player_a).await;
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);

    let room_id = server
        .get_client_room(&player_a)
        .await
        .expect("member has a room");
    assert_eq!(
        server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .lobby_state,
        LobbyState::Finalized,
        "fixture precondition: the game has started"
    );

    server
        .handle_join_as_spectator(
            &observer,
            "finalized-spectate".to_string(),
            "FINAL1".to_string(),
            "Observer".to_string(),
            None,
        )
        .await;

    match recv(&mut observer_rx).await.as_ref() {
        ServerMessage::SpectatorJoined(payload) => {
            assert_eq!(payload.current_players.len(), 2);
            for player in &payload.current_players {
                assert!(
                    player.is_ready,
                    "a finalized room's members are ready: {:?}",
                    payload.current_players
                );
            }
        }
        other => panic!("observer expected SpectatorJoined, got {other:?}"),
    }
}

/// A spectator's room snapshot must report readiness from the same source the
/// members' own snapshots use. Readiness lives in the coordinator, never in the
/// stored player record during the lobby, so projecting the stored flag shows a
/// spectator an all-unready lobby no matter what the members did — and the
/// spectator receives no lobby broadcasts that could correct it.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn spectator_snapshot_reports_live_readiness() {
    let server = create_test_server().await;
    let (player_a, mut rx_a) = register_client(&server).await;
    let (player_b, mut rx_b) = register_client(&server).await;
    let (observer, mut observer_rx) = register_client(&server).await;

    server
        .handle_join_room(
            &player_a,
            "spectated-game".to_string(),
            Some("SPECT1".to_string()),
            "PlayerA".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    server
        .handle_join_room(
            &player_b,
            "spectated-game".to_string(),
            Some("SPECT1".to_string()),
            "PlayerB".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);

    server.handle_player_ready(&player_a).await;
    server.handle_player_ready(&player_b).await;
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);

    server
        .handle_join_as_spectator(
            &observer,
            "spectated-game".to_string(),
            "SPECT1".to_string(),
            "Observer".to_string(),
            None,
        )
        .await;

    match recv(&mut observer_rx).await.as_ref() {
        ServerMessage::SpectatorJoined(payload) => {
            assert_eq!(
                payload.lobby_state,
                LobbyState::Lobby,
                "fixture precondition: the observed room is still in its lobby"
            );
            assert_eq!(payload.current_players.len(), 2);
            for player in &payload.current_players {
                assert!(
                    player.is_ready,
                    "the spectator snapshot must report the live ready state: {:?}",
                    payload.current_players
                );
            }
        }
        other => panic!("observer expected SpectatorJoined, got {other:?}"),
    }
}

/// A spectator cannot finalize the lobby (`docs/concepts/spectator-mode.md`:
/// spectators are strictly read-only and cannot affect the ready-up flow).
///
/// The start path trusts the caller's room assignment ("the sender is already
/// known to be in this room") and never re-checks roster membership under the
/// room mutation gate, so the read-only contract is enforced only by the
/// fail-closed coupling in spectator admission: `join_owned` requires
/// `get_client_room(..).is_none()` and never assigns the spectator's
/// connection to the room, so a spectator's `StartGame` dispatch resolves no
/// room and refuses `NOT_IN_ROOM` before the coordinator. If a future change
/// gives spectator connections a room assignment (for example, to deliver
/// room snapshots or broadcasts to spectators — the gap `spectator-mode.md`
/// records as a known limitation), this pin fails instead of silently
/// letting a spectator start every authority-less room whose players are all
/// ready.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn spectator_start_game_cannot_finalize_the_lobby() {
    use crate::protocol::ClientMessage;

    let server = create_test_server().await;
    let (player_a, mut rx_a) = register_client(&server).await;
    let (player_b, mut rx_b) = register_client(&server).await;
    let (observer, mut observer_rx) = register_client(&server).await;

    // An authority-less lobby (`supports_authority: false`): its `StartGame`
    // authorization is "any member may start", which is exactly the rule a
    // roomed spectator frame would pass. Both players ready removes every
    // other gate between the frame and a finalized room.
    server
        .handle_join_room(
            &player_a,
            "spectated-start".to_string(),
            Some("SPECT2".to_string()),
            "PlayerA".to_string(),
            Some(4),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    server
        .handle_join_room(
            &player_b,
            "spectated-start".to_string(),
            Some("SPECT2".to_string()),
            "PlayerB".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);

    server.handle_player_ready(&player_a).await;
    server.handle_player_ready(&player_b).await;
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);

    server
        .handle_join_as_spectator(
            &observer,
            "spectated-start".to_string(),
            "SPECT2".to_string(),
            "Observer".to_string(),
            None,
        )
        .await;
    match recv(&mut observer_rx).await.as_ref() {
        ServerMessage::SpectatorJoined(_) => {}
        other => panic!("observer expected SpectatorJoined, got {other:?}"),
    }

    // The spectator's `StartGame` goes through the real router dispatch and
    // must be refused without reaching the coordinator's start path.
    server
        .handle_client_message(&observer, ClientMessage::StartGame)
        .await;
    match recv(&mut observer_rx).await.as_ref() {
        ServerMessage::Error { error_code, .. } => {
            assert_eq!(
                *error_code,
                Some(ErrorCode::NotInRoom),
                "a spectator's StartGame must be refused as roomless"
            );
        }
        other => panic!("observer expected an Error refusal, got {other:?}"),
    }

    // The lobby stays open with its ready state intact: the spectator frame
    // never reached the coordinator's start path, so nothing finalized (a
    // finalize would flip `LobbyState` and clear the coordinator's ready set).
    let room_id = server
        .get_client_room(&player_a)
        .await
        .expect("player_a stays seated");
    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room readable")
        .expect("room still exists");
    assert_eq!(
        room.lobby_state,
        LobbyState::Lobby,
        "a spectator frame must never finalize the lobby"
    );
    let ready = server
        .room_coordinator
        .current_ready_players(&room_id)
        .await;
    let mut ready = ready;
    ready.sort_unstable();
    let mut expected_ready = vec![player_a, player_b];
    expected_ready.sort_unstable();
    assert_eq!(
        ready, expected_ready,
        "the refused start must not disturb the ready set"
    );
}

/// Room-uniform lobby broadcasts reach each member exactly once, even with
/// per-frame `recv` awaits interleaved between awaited operations and with
/// parked idle windows auto-advancing the paused clock between them (#713).
///
/// The #713 observation suspected the room-event lane's lease/stall recovery
/// of re-running a completed publication when tokio's auto-advanced paused
/// time tripped a lease deadline between yield points. That mechanism does
/// not exist: the lane's mutation lease is a plain `tokio::sync::Mutex` with
/// no TTL and no recovery path, and the drain executes each enqueued job
/// exactly once. This pin encodes the report's detection recipe — interleaved
/// expects consume one copy per toggle, then a drain must find no second
/// copy — so the duplicate-delivery class stays pinned at the ready-toggle
/// seam (audit ledger, #713 disposition).
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn interleaved_awaits_deliver_each_lobby_broadcast_exactly_once() {
    let server = create_test_server().await;
    let (player_a, mut rx_a) = register_client(&server).await;
    let (player_b, mut rx_b) = register_client(&server).await;

    server
        .handle_join_room(
            &player_a,
            "exactly-once".to_string(),
            Some("ONCE12".to_string()),
            "PlayerA".to_string(),
            Some(4),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    server
        .handle_join_room(
            &player_b,
            "exactly-once".to_string(),
            Some("ONCE12".to_string()),
            "PlayerB".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    drain_pending(&mut rx_a);
    drain_pending(&mut rx_b);

    server.handle_player_ready(&player_a).await;
    expect_lobby_state_changed(&mut rx_a, false, "player_a").await;
    expect_lobby_state_changed(&mut rx_b, false, "player_b").await;

    // Fully idle parked windows let the paused clock auto-advance past any
    // lease deadline the report suspected. No publication may re-run across
    // them, and no frame may arrive during them.
    assert_silent(&mut rx_a).await;
    assert_silent(&mut rx_b).await;

    server.handle_player_ready(&player_b).await;
    expect_lobby_state_changed(&mut rx_a, true, "player_a").await;
    expect_lobby_state_changed(&mut rx_b, true, "player_b").await;

    for (rx, who) in [(&mut rx_a, "player_a"), (&mut rx_b, "player_b")] {
        let duplicates = count_lobby_state_changed(rx);
        assert_eq!(
            duplicates, 0,
            "{who} received a second copy of a toggle's LobbyStateChanged"
        );
    }
}

/// Count the `LobbyStateChanged` frames still queued for a receiver. The
/// exactly-once pin drains with it after its interleaved expects: any second
/// copy of a toggle's broadcast fails the count.
fn count_lobby_state_changed(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) -> usize {
    let mut count = 0;
    loop {
        match receiver.try_recv() {
            Ok(message) => {
                if matches!(message.as_ref(), ServerMessage::LobbyStateChanged { .. }) {
                    count += 1;
                }
            }
            Err(_) => return count,
        }
    }
}

async fn poll_room_operation_to_gate<F: std::future::Future>(
    mut operation: std::pin::Pin<&mut F>,
    gate: &crate::coordination::RoomEventMutationGuard,
) {
    let attempts = gate.mutation_attempt_count_for_test();
    assert!(futures_util::poll!(operation.as_mut()).is_pending());
    timeout(
        Duration::from_secs(1),
        gate.wait_for_mutation_attempt_after_for_test(attempts),
    )
    .await
    .expect("the operation must enter the room mutation queue before the next actor");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_cancels_ready_waiting_for_room_mutation() {
    check_lobby_command_admission(ClientMessage::PlayerReady, SocketAction::CloseWhileWaiting)
        .await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_cancels_start_waiting_for_room_mutation() {
    check_lobby_command_admission(ClientMessage::StartGame, SocketAction::CloseWhileWaiting).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn open_socket_completes_lobby_commands_after_room_mutation_wait() {
    for message in [ClientMessage::PlayerReady, ClientMessage::StartGame] {
        check_lobby_command_admission(message, SocketAction::StayOpen).await;
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn queued_lobby_commands_survive_canceled_socket_dispatch() {
    for message in [ClientMessage::PlayerReady, ClientMessage::StartGame] {
        check_lobby_command_admission(message, SocketAction::CancelDispatchWhileOpen).await;
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn lobby_refusal_releases_closing_socket_while_routes_are_held() {
    check_lobby_refusal_delivery(false).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn lobby_refusal_releases_closing_socket_while_reply_queue_is_full() {
    check_lobby_refusal_delivery(true).await;
}

/// #826: A private refusal must not hold up departure after close.
async fn check_lobby_refusal_delivery(full_queue: bool) {
    use crate::coordination::{CloseReason, MessageCoordinator};

    for (start_game, close_source) in [(true, false), (false, false), (true, true), (false, true)] {
        let (server, coordinator) = create_lobby_refusal_test_server().await;
        let (source, mut replies) = register_client(&server).await;
        server
            .handle_join_room(
                &source,
                "lobby-refusal-close".into(),
                Some("REFUSE".into()),
                "Source".into(),
                Some(2),
                Some(false),
                None,
                None,
                None,
            )
            .await;
        // A finalized lobby refuses before consulting the held routing map.
        let finalized = !start_game || !full_queue;
        if finalized {
            server.handle_player_ready(&source).await;
            server.handle_start_game(&source).await;
        }
        drain_pending(&mut replies);
        if full_queue {
            for _ in 0..replies.max_capacity() {
                coordinator
                    .send_to_player(&source, Arc::new(ServerMessage::Pong))
                    .await
                    .unwrap();
            }
        }
        let backpressure = &coordinator.metrics.websocket_backpressure_events;
        let before = backpressure.load(Ordering::Acquire);
        let room = server.get_client_room(&source).await.unwrap();
        let lifecycle = server.client_lifecycle(&source).unwrap();
        let command = if start_game {
            ClientMessage::StartGame
        } else {
            ClientMessage::PlayerReady
        };
        let mut dispatch = Box::pin(server.handle_client_message_from_lifecycle(
            &source,
            command,
            Arc::clone(&lifecycle),
        ));
        let gate = coordinator.lock_room_event_mutation(&room).await;
        poll_room_operation_to_gate(dispatch.as_mut(), &gate).await;
        let routes = if full_queue {
            None
        } else {
            Some(coordinator.local_clients.write().await)
        };
        drop(gate);
        // The room decision runs before the private reply and releases the gate.
        drop(
            timeout(
                Duration::from_secs(1),
                coordinator.lock_room_event_mutation(&room),
            )
            .await
            .expect("refusal must release the room gate before waiting on delivery"),
        );
        if full_queue {
            timeout(Duration::from_secs(1), async {
                while backpressure.load(Ordering::Acquire) == before {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("refusal must reach the full reply queue");
        }
        assert!(futures_util::poll!(dispatch.as_mut()).is_pending());
        let mut teardown = Box::pin(lifecycle.lock());
        assert!(futures_util::poll!(teardown.as_mut()).is_pending());

        if close_source {
            assert!(server
                .connection_manager
                .request_close_for(&source, CloseReason::ActivityTimeout));
            timeout(Duration::from_millis(10), dispatch)
                .await
                .expect("close must release dispatch before the reply can proceed");
            drop(
                timeout(Duration::from_millis(10), teardown)
                    .await
                    .expect("close must release the lifecycle before the reply can proceed"),
            );
            if full_queue {
                assert_eq!(replies.len(), replies.max_capacity());
                let closed = &coordinator.metrics.websocket_deliveries_channel_closed;
                let before = closed.load(Ordering::Acquire);
                replies.close();
                timeout(Duration::from_secs(1), async {
                    while closed.load(Ordering::Acquire) == before {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("owned reply must finish delivery accounting");
                assert_eq!(closed.load(Ordering::Acquire), before + 1);
            } else {
                assert!(replies.is_empty());
            }
        } else {
            drop(routes);
            for _ in 0..replies.len() {
                assert!(matches!(
                    recv(&mut replies).await.as_ref(),
                    ServerMessage::Pong
                ));
            }
            timeout(Duration::from_secs(1), dispatch)
                .await
                .expect("open socket must finish after reply capacity returns");
            let reply = recv(&mut replies).await;
            let (expected_message, expected_code) = if !finalized {
                (
                    "Cannot start the game: every player must be ready first.",
                    ErrorCode::GameStartNotReady,
                )
            } else if start_game {
                ("The game has already started.", ErrorCode::InvalidRoomState)
            } else {
                (
                    "Cannot change ready status: the game has already started.",
                    ErrorCode::InvalidRoomState,
                )
            };
            assert!(
                matches!(reply.as_ref(),
                ServerMessage::Error { message, error_code: Some(code) }
                    if message == expected_message && *code == expected_code
                ),
                "{reply:?}"
            );
            assert!(replies.is_empty());
        }
    }
}

async fn create_lobby_refusal_test_server() -> (
    Arc<EnhancedGameServer>,
    Arc<crate::server::InMemoryMessageCoordinator>,
) {
    let coordinator = Arc::new(crate::server::InMemoryMessageCoordinator::new());
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        coordinator.clone(),
        Arc::new(crate::server::InMemoryDistributedLock::new()),
        Arc::new(crate::database::InMemoryDatabase::new()),
    )
    .await;
    (server, coordinator)
}

/// #826: Once a lobby refusal waits on routing, close still allows room teardown.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_socket_lobby_refusal_does_not_hold_up_reconnect() {
    use crate::coordination::{CloseReason, MessageCoordinator};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

    type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
    const BOUND: Duration = Duration::from_secs(5);

    async fn send(socket: &mut Socket, command: ClientMessage) {
        timeout(
            BOUND,
            socket.send(Message::text(serde_json::to_string(&command).unwrap())),
        )
        .await
        .unwrap()
        .unwrap();
    }

    async fn receive(socket: &mut Socket) -> ServerMessage {
        let frame = timeout(BOUND, socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str(frame.to_text().unwrap()).unwrap()
    }

    async fn receive_until(socket: &mut Socket, matches: impl Fn(&ServerMessage) -> bool) {
        timeout(BOUND, async {
            loop {
                let message = receive(socket).await;
                assert!(
                    !matches!(message, ServerMessage::Error { .. }),
                    "{message:?}"
                );
                if matches(&message) {
                    break;
                }
            }
        })
        .await
        .expect("expected lobby event");
    }

    async fn connect(url: &str) -> Socket {
        let (mut socket, _) = timeout(BOUND, connect_async(url)).await.unwrap().unwrap();
        send(
            &mut socket,
            ClientMessage::Authenticate {
                app_id: "lobby-test".into(),
                connect_token: None,
                sdk_version: None,
                platform: None,
                game_data_format: None,
                protocol_version: Some(3),
                supported_transports: Some(vec![Transport::Relay]),
                supported_topologies: Some(vec![Topology::Relay]),
                requested_capabilities: None,
                game_data_codecs: None,
            },
        )
        .await;
        assert!(matches!(
            receive(&mut socket).await,
            ServerMessage::Authenticated { .. }
        ));
        assert!(matches!(
            receive(&mut socket).await,
            ServerMessage::ProtocolInfo(_)
        ));
        socket
    }

    let (server, coordinator) = create_lobby_refusal_test_server().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/v3/ws", listener.local_addr().unwrap());
    let app = crate::websocket::create_standalone_router("*").with_state(Arc::clone(&server));
    let (shutdown, stop) = tokio::sync::oneshot::channel();
    let serve = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = stop.await;
        })
        .await
        .unwrap();
    });
    let join = |name: &str| ClientMessage::JoinRoom {
        game_name: "websocket-lobby-refusal".into(),
        room_code: Some("REFUSE".into()),
        player_name: name.into(),
        max_players: Some(2),
        supports_authority: Some(false),
        relay_transport: None,
        password: None,
        join_only: None,
    };
    let mut socket = connect(&url).await;
    send(&mut socket, join("Source")).await;
    let ServerMessage::RoomJoined(joined) = receive(&mut socket).await else {
        panic!("source must join");
    };
    let (source, room) = (joined.player_id, joined.room_id);
    let token = joined.reconnection_token.expect("v3 reconnect token");
    let mut peer_socket = connect(&url).await;
    send(&mut peer_socket, join("Peer")).await;
    let ServerMessage::RoomJoined(peer_joined) = receive(&mut peer_socket).await else {
        panic!("peer must join");
    };
    assert_eq!(peer_joined.room_id, room);
    let peer = peer_joined.player_id;
    send(&mut peer_socket, ClientMessage::PlayerReady).await;
    send(&mut socket, ClientMessage::PlayerReady).await;
    receive_until(&mut socket, |message| {
        matches!(
            message,
            ServerMessage::LobbyStateChanged {
                all_ready: true,
                ..
            }
        )
    })
    .await;
    send(&mut socket, ClientMessage::StartGame).await;
    for socket in [&mut socket, &mut peer_socket] {
        receive_until(socket, |message| {
            matches!(message, ServerMessage::GameStarting { .. })
        })
        .await;
    }

    let gate = coordinator.lock_room_event_mutation(&room).await;
    let attempts = gate.mutation_attempt_count_for_test();
    send(&mut socket, ClientMessage::StartGame).await;
    timeout(
        BOUND,
        gate.wait_for_mutation_attempt_after_for_test(attempts),
    )
    .await
    .expect("duplicate start reaches the room gate");
    let routes = coordinator.local_clients.write().await;
    drop(gate);
    let gate = timeout(BOUND, coordinator.lock_room_event_mutation(&room))
        .await
        .expect("start releases the room gate before its refusal");
    let attempts = gate.mutation_attempt_count_for_test();
    let lifecycle = server.client_lifecycle(&source).unwrap();
    assert!(server
        .connection_manager
        .request_close_for(&source, CloseReason::ActivityTimeout));
    let close = timeout(BOUND, async {
        loop {
            match socket.next().await.unwrap().unwrap() {
                Message::Close(Some(frame)) => break frame,
                Message::Text(text) => assert!(!matches!(
                    serde_json::from_str::<ServerMessage>(&text).unwrap(),
                    ServerMessage::Error {
                        error_code: Some(ErrorCode::InvalidRoomState),
                        ..
                    }
                )),
                _ => {}
            }
        }
    })
    .await
    .expect("source receives semantic close");
    assert_eq!(u16::from(close.code), 4003);
    let teardown = timeout(
        BOUND,
        gate.wait_for_mutation_attempt_after_for_test(attempts),
    )
    .await;
    drop(routes);
    drop(gate);
    drop(socket);
    teardown.expect("teardown reaches the room while the refusal route is still held");
    timeout(BOUND, lifecycle.wait_for_unregister())
        .await
        .unwrap();

    let mut replacement = connect(&url).await;
    send(
        &mut replacement,
        ClientMessage::Reconnect {
            player_id: source,
            room_id: room,
            auth_token: token,
        },
    )
    .await;
    let ServerMessage::Reconnected(restored) = receive(&mut replacement).await else {
        panic!("replacement must receive the reconnect baseline");
    };
    assert_eq!((restored.player_id, restored.room_id), (source, room));
    assert_eq!(restored.lobby_state, LobbyState::Finalized);
    assert!(restored
        .current_players
        .iter()
        .any(|player| player.id == peer));
    assert!(!restored
        .missed_events
        .iter()
        .any(|event| matches!(event, ServerMessage::Error { .. })));
    send(&mut replacement, ClientMessage::Ping).await;
    timeout(BOUND, async {
        loop {
            match receive(&mut replacement).await {
                ServerMessage::Pong => break,
                ServerMessage::SessionPlan(_) => {}
                other => panic!("unexpected message after reconnect: {other:?}"),
            }
        }
    })
    .await
    .expect("replacement can send a fresh command");
    send(&mut peer_socket, ClientMessage::Ping).await;
    receive_until(&mut peer_socket, |message| {
        matches!(message, ServerMessage::Pong)
    })
    .await;
    drop(replacement);
    drop(peer_socket);
    shutdown.send(()).unwrap();
    timeout(BOUND, serve).await.unwrap().unwrap();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SocketAction {
    CloseWhileWaiting,
    StayOpen,
    CancelDispatchWhileOpen,
}

async fn check_lobby_command_admission(message: ClientMessage, action: SocketAction) {
    use crate::coordination::CloseReason;
    use std::collections::BTreeSet;

    let start_game = matches!(message, ClientMessage::StartGame);

    let server = create_test_server_with_session(mesh_session_config()).await;
    let (source, mut source_messages) = register_client(&server).await;
    let (peer, mut peer_messages) = register_client(&server).await;
    for (id, name) in [(source, "Source"), (peer, "Peer")] {
        server.set_client_protocol(&id, v3_webrtc());
        server
            .handle_join_room(
                &id,
                "lobby-command-close".to_string(),
                Some("CLOSE2".to_string()),
                name.to_string(),
                Some(2),
                Some(false),
                None,
                None,
                None,
            )
            .await;
    }
    for messages in [&mut source_messages, &mut peer_messages] {
        let joined = recv(messages).await;
        assert!(
            matches!(joined.as_ref(), ServerMessage::RoomJoined(_)),
            "{joined:?}"
        );
    }
    if start_game {
        server.handle_player_ready(&source).await;
        server.handle_player_ready(&peer).await;
    }
    drain_pending(&mut source_messages);
    drain_pending(&mut peer_messages);

    let room_id = server.get_client_room(&source).await.expect("joined room");
    let mut ready_before = server
        .room_coordinator
        .current_ready_players(&room_id)
        .await;
    ready_before.sort_unstable();
    assert_eq!(ready_before.len(), if start_game { 2 } else { 0 });

    let lifecycle = server.client_lifecycle(&source).expect("source lifecycle");
    let gate = server
        .message_coordinator
        .lock_room_event_mutation(&room_id)
        .await;
    let mut operation = Box::pin(server.handle_client_message_from_lifecycle(
        &source,
        message,
        Arc::clone(&lifecycle),
    ));
    poll_room_operation_to_gate(operation.as_mut(), &gate).await;
    let queued = peer_messages.try_recv();
    assert!(
        matches!(queued, Err(mpsc::error::TryRecvError::Empty)),
        "{queued:?}"
    );

    if action == SocketAction::CloseWhileWaiting {
        assert!(server
            .connection_manager
            .request_close_for(&source, CloseReason::Unregistered));
        timeout(Duration::from_millis(10), operation.as_mut())
            .await
            .expect("closing command must return while the room gate is held");
        let teardown = timeout(Duration::from_millis(10), lifecycle.lock())
            .await
            .expect("close must release the lifecycle for teardown");
        drop(teardown);
    }
    match action {
        SocketAction::CloseWhileWaiting => drop(gate),
        SocketAction::StayOpen => {
            drop(gate);
            timeout(Duration::from_secs(1), operation)
                .await
                .expect("open command must complete after gate release");
        }
        SocketAction::CancelDispatchWhileOpen => {
            // The worker has queued for room mutation. Canceling the caller
            // leaves it queued while the source stays open.
            drop(operation);
            drop(gate);
            let completed = timeout(Duration::from_secs(1), lifecycle.lock())
                .await
                .expect("the owned transaction must finish and release the lifecycle");
            drop(completed);
        }
    }
    // Pass the room gate again to expose any leftover owned room work.
    drop(
        server
            .message_coordinator
            .lock_room_event_mutation(&room_id)
            .await,
    );
    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("read stored room")
        .expect("room remains present");
    let mut ready_after = server
        .room_coordinator
        .current_ready_players(&room_id)
        .await;
    ready_after.sort_unstable();
    if action == SocketAction::CloseWhileWaiting {
        assert_eq!(room.lobby_state, LobbyState::Lobby);
        assert_eq!(ready_after, ready_before);
        assert!(server.active_session_plan(&room_id).is_none());
    } else if start_game {
        assert_eq!(room.lobby_state, LobbyState::Finalized);
        assert_eq!(ready_after, ready_before);
        let members = BTreeSet::from([source, peer]);
        let mut generation = None;
        for (other, messages) in [(peer, &mut source_messages), (source, &mut peer_messages)] {
            let starting = recv(messages).await;
            let ServerMessage::GameStarting { peer_connections } = starting.as_ref() else {
                panic!("expected GameStarting, received {starting:?}");
            };
            assert_eq!(peer_connections.len(), members.len());
            assert_eq!(
                peer_connections
                    .iter()
                    .map(|peer| peer.player_id)
                    .collect::<BTreeSet<_>>(),
                members
            );
            let message = recv(messages).await;
            let ServerMessage::SessionPlan(plan) = message.as_ref() else {
                panic!("expected SessionPlan, received {message:?}");
            };
            assert_eq!(plan.topology, Topology::Mesh);
            assert_eq!(plan.transport, Transport::WebRtc);
            assert_eq!(plan.peers.len(), 1);
            assert_eq!(plan.peers.first().map(|peer| peer.player_id), Some(other));
            assert_eq!(*generation.get_or_insert(plan.generation), plan.generation);
        }
    } else {
        assert_eq!(room.lobby_state, LobbyState::Lobby);
        assert_eq!(ready_after, vec![source]);
        for messages in [&mut source_messages, &mut peer_messages] {
            assert!(matches!(
                recv(messages).await.as_ref(),
                ServerMessage::LobbyStateChanged { lobby_state: LobbyState::Lobby, ready_players, all_ready: false }
                    if ready_players.as_slice() == [source]
            ));
        }
    }
    for messages in [&mut source_messages, &mut peer_messages] {
        let queued = messages.try_recv();
        assert!(
            matches!(queued, Err(mpsc::error::TryRecvError::Empty)),
            "{queued:?}"
        );
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_socket_teardown_reaches_room_gate_while_ready_waits() {
    check_socket_teardown_at_room_gate(ClientMessage::PlayerReady).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_socket_teardown_reaches_room_gate_while_authority_waits() {
    check_socket_teardown_at_room_gate(ClientMessage::AuthorityRequest {
        become_authority: false,
    })
    .await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_socket_teardown_reaches_room_gate_while_player_leave_waits() {
    check_socket_teardown_at_room_gate(ClientMessage::LeaveRoom).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_socket_teardown_reaches_room_gate_while_spectator_leave_waits() {
    check_socket_teardown_at_room_gate(ClientMessage::LeaveSpectator).await;
}

async fn check_socket_teardown_at_room_gate(command: ClientMessage) {
    use crate::coordination::CloseReason;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message};

    let server = create_test_server().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app =
        crate::websocket::create_router("http://localhost:3000").with_state(Arc::clone(&server));
    let (shutdown, stop) = tokio::sync::oneshot::channel::<()>();
    let serve = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = stop.await;
        })
        .await
        .unwrap();
    });
    let bound = Duration::from_secs(5);
    let (mut socket, _) = timeout(bound, connect_async(format!("ws://{addr}/ws")))
        .await
        .expect("WebSocket upgrade deadline")
        .expect("WebSocket upgrade succeeds");
    let join_room = ClientMessage::JoinRoom {
        game_name: "closing-command".into(),
        room_code: Some("CLOSE8".into()),
        player_name: "Closing".into(),
        max_players: Some(2),
        supports_authority: Some(matches!(command, ClientMessage::AuthorityRequest { .. })),
        relay_transport: None,
        password: None,
        join_only: None,
    };
    let mut member_messages = None;
    let join = if matches!(command, ClientMessage::LeaveSpectator) {
        let (member, mut messages) = register_client(&server).await;
        server.handle_client_message(&member, join_room).await;
        drain_pending(&mut messages);
        member_messages = Some(messages);
        ClientMessage::JoinAsSpectator {
            game_name: "closing-command".into(),
            room_code: "CLOSE8".into(),
            spectator_name: "Observer".into(),
            password: None,
        }
    } else {
        join_room
    };
    socket
        .send(Message::text(serde_json::to_string(&join).unwrap()))
        .await
        .unwrap();
    let frame = timeout(bound, socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let joined = serde_json::from_str::<ServerMessage>(frame.to_text().unwrap()).unwrap();
    let (room_id, actor_id) = match joined {
        ServerMessage::RoomJoined(joined) => (joined.room_id, joined.player_id),
        ServerMessage::SpectatorJoined(joined) => (joined.room_id, joined.spectator_id),
        _ => panic!("expected a join response, received {joined:?}"),
    };
    if let Some(messages) = &mut member_messages {
        let event = timeout(bound, messages.recv()).await.unwrap().unwrap();
        assert!(matches!(
            event.as_ref(),
            ServerMessage::NewSpectatorJoined { spectator, .. } if spectator.id == actor_id
        ));
    }

    let gate = server
        .message_coordinator
        .lock_room_event_mutation(&room_id)
        .await;
    let attempts = gate.mutation_attempt_count_for_test();
    let command = serde_json::to_string(&command).unwrap();
    socket.send(Message::text(command)).await.unwrap();
    timeout(
        bound,
        gate.wait_for_mutation_attempt_after_for_test(attempts),
    )
    .await
    .expect("the socket command must queue for room mutation");
    let attempts = gate.mutation_attempt_count_for_test();
    assert!(server
        .connection_manager
        .request_close_for(&actor_id, CloseReason::ActivityTimeout));

    let (teardown_arrival, close_frame) = tokio::join!(
        timeout(
            bound,
            gate.wait_for_mutation_attempt_after_for_test(attempts)
        ),
        timeout(bound, async {
            while let Some(frame) = socket.next().await {
                if let Message::Close(frame) = frame.expect("WebSocket receive succeeds") {
                    return frame;
                }
            }
            None
        })
    );
    // Let teardown finish even when the regression assertion will fail.
    drop(gate);
    drop(socket);
    shutdown.send(()).unwrap();
    assert_eq!(server.wait_for_shutdown_connections(bound).await, 0);
    timeout(bound, serve).await.unwrap().unwrap();
    assert_eq!(
        close_frame
            .expect("wire close deadline")
            .map(|frame| u16::from(frame.code)),
        Some(4003)
    );
    teardown_arrival.expect("teardown must enter the room mutation queue before the gate opens");
    if let Some(messages) = &mut member_messages {
        assert!(matches!(
            messages.try_recv().unwrap().as_ref(),
            ServerMessage::SpectatorDisconnected {
                spectator_id, reason: Some(crate::protocol::SpectatorStateChangeReason::Disconnected),
                ..
            } if *spectator_id == actor_id
        ));
        assert!(messages.is_empty());
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn concurrent_unready_and_start_follow_room_gate_order() {
    for start_first in [true, false] {
        let server = create_test_server_with_session(mesh_session_config()).await;
        let (starter, mut starter_messages) = register_client(&server).await;
        let (toggler, mut toggler_messages) = register_client(&server).await;
        server.set_client_protocol(&starter, v3_webrtc());
        server.set_client_protocol(&toggler, v3_webrtc());
        for (id, name) in [(starter, "Starter"), (toggler, "Toggler")] {
            server
                .handle_join_room(
                    &id,
                    "ready-start-contention".to_string(),
                    Some("RACE08".to_string()),
                    name.to_string(),
                    Some(2),
                    Some(false),
                    None,
                    None,
                    None,
                )
                .await;
        }
        server.handle_player_ready(&starter).await;
        server.handle_player_ready(&toggler).await;
        drain_pending(&mut starter_messages);
        drain_pending(&mut toggler_messages);
        let room_id = server.get_client_room(&starter).await.expect("joined room");
        let gate = server
            .message_coordinator
            .lock_room_event_mutation(&room_id)
            .await;
        let start = server.handle_start_game(&starter);
        let toggle = server.handle_player_ready(&toggler);
        tokio::pin!(start, toggle);
        if start_first {
            poll_room_operation_to_gate(start.as_mut(), &gate).await;
            poll_room_operation_to_gate(toggle.as_mut(), &gate).await;
        } else {
            poll_room_operation_to_gate(toggle.as_mut(), &gate).await;
            poll_room_operation_to_gate(start.as_mut(), &gate).await;
        }
        for messages in [&mut starter_messages, &mut toggler_messages] {
            let pending = messages.try_recv();
            assert!(
                matches!(pending, Err(mpsc::error::TryRecvError::Empty)),
                "both handlers must wait for the room gate: {pending:?}"
            );
        }
        drop(gate);
        tokio::join!(start, toggle);

        let stored = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("read final room")
            .expect("room remains present");
        if start_first {
            assert_eq!(stored.lobby_state, LobbyState::Finalized);
            assert_eq!(stored.ready_players.len(), 2);
            assert!(stored.ready_players.contains(&starter));
            assert!(stored.ready_players.contains(&toggler));
            let mut snapshot_ready = server
                .room_coordinator
                .current_ready_players(&room_id)
                .await;
            let mut durable_ready = stored.ready_players.clone();
            snapshot_ready.sort_unstable();
            durable_ready.sort_unstable();
            assert_eq!(snapshot_ready, durable_ready);
            for messages in [&mut starter_messages, &mut toggler_messages] {
                assert!(matches!(
                    recv(messages).await.as_ref(),
                    ServerMessage::GameStarting { .. }
                ));
                match recv(messages).await.as_ref() {
                    ServerMessage::SessionPlan(plan) => {
                        assert_eq!(plan.topology, Topology::Mesh);
                        assert_eq!(plan.transport, Transport::WebRtc);
                    }
                    other => panic!("expected mesh session plan, received {other:?}"),
                }
            }
            assert!(matches!(
                recv(&mut toggler_messages).await.as_ref(),
                ServerMessage::Error {
                    error_code: Some(ErrorCode::InvalidRoomState),
                    ..
                }
            ));
        } else {
            assert_eq!(stored.lobby_state, LobbyState::Lobby);
            assert!(stored.ready_players.is_empty());
            assert_eq!(
                server
                    .room_coordinator
                    .current_ready_players(&room_id)
                    .await,
                vec![starter]
            );
            for messages in [&mut starter_messages, &mut toggler_messages] {
                match recv(messages).await.as_ref() {
                    ServerMessage::LobbyStateChanged {
                        lobby_state,
                        ready_players,
                        all_ready,
                    } => {
                        assert_eq!(*lobby_state, LobbyState::Lobby);
                        assert_eq!(*ready_players, vec![starter]);
                        assert!(!all_ready);
                    }
                    other => panic!("expected unready snapshot, received {other:?}"),
                }
            }
            assert!(matches!(
                recv(&mut starter_messages).await.as_ref(),
                ServerMessage::Error {
                    error_code: Some(ErrorCode::GameStartNotReady),
                    ..
                }
            ));
        }
        for messages in [&mut starter_messages, &mut toggler_messages] {
            let pending = messages.try_recv();
            assert!(
                matches!(pending, Err(mpsc::error::TryRecvError::Empty)),
                "the completed history must contain no extra frame: {pending:?}"
            );
        }
        if !start_first {
            server.handle_player_ready(&toggler).await;
            for messages in [&mut starter_messages, &mut toggler_messages] {
                expect_lobby_state_changed(messages, true, "recovered member").await;
            }
            server.handle_start_game(&starter).await;
            for messages in [&mut starter_messages, &mut toggler_messages] {
                assert!(matches!(
                    recv(messages).await.as_ref(),
                    ServerMessage::GameStarting { .. }
                ));
                assert!(matches!(
                    recv(messages).await.as_ref(),
                    ServerMessage::SessionPlan(_)
                ));
                let pending = messages.try_recv();
                assert!(
                    matches!(pending, Err(mpsc::error::TryRecvError::Empty)),
                    "the recovered history must contain no extra frame: {pending:?}"
                );
            }
            let recovered = server
                .database
                .get_room_by_id(&room_id)
                .await
                .expect("read recovered room")
                .expect("recovered room exists");
            assert_eq!(recovered.lobby_state, LobbyState::Finalized);
            assert_eq!(recovered.ready_players.len(), 2);
            assert!(recovered.ready_players.contains(&starter));
            assert!(recovered.ready_players.contains(&toggler));
        }
    }
}

// Audit #826: a new member and game start must share one membership boundary.
// Paused time keeps the liveness deadlines independent of interpreter speed.
#[tokio::test(start_paused = true)]
async fn concurrent_join_and_start_follow_room_membership_order() {
    use std::collections::BTreeSet;

    fn mesh_plan_generation(
        message: &ServerMessage,
        recipient: PlayerId,
        members: &BTreeSet<PlayerId>,
    ) -> crate::protocol::SessionGeneration {
        let ServerMessage::SessionPlan(plan) = message else {
            panic!("expected mesh session plan, received {message:?}");
        };
        assert_eq!(plan.topology, Topology::Mesh);
        assert_eq!(plan.transport, Transport::WebRtc);
        assert_eq!(
            plan.peers
                .iter()
                .map(|p| p.player_id)
                .collect::<BTreeSet<_>>(),
            members
                .iter()
                .copied()
                .filter(|id| *id != recipient)
                .collect(),
        );
        for peer in &plan.peers {
            assert_eq!(peer.initiate, recipient < peer.player_id);
        }
        plan.generation
    }

    for start_first in [true, false] {
        let server = create_test_server_with_session(mesh_session_config()).await;
        let (starter, mut starter_messages) = register_client(&server).await;
        let (member, mut member_messages) = register_client(&server).await;
        let (joiner, mut joiner_messages) = register_client(&server).await;
        for id in [starter, member, joiner] {
            server.set_client_protocol(&id, v3_webrtc());
        }
        for (id, name) in [(starter, "Starter"), (member, "Member")] {
            server
                .handle_join_room(
                    &id,
                    "join-start-contention".into(),
                    Some("JOIN08".into()),
                    name.into(),
                    Some(3),
                    Some(false),
                    None,
                    None,
                    None,
                )
                .await;
        }
        server.handle_player_ready(&starter).await;
        server.handle_player_ready(&member).await;
        drain_pending(&mut starter_messages);
        drain_pending(&mut member_messages);
        let room_id = server.get_client_room(&starter).await.unwrap();
        let incumbents = BTreeSet::from([starter, member]);
        let everyone = BTreeSet::from([starter, member, joiner]);
        let gate = server
            .message_coordinator
            .lock_room_event_mutation(&room_id)
            .await;
        let start = server.handle_start_game(&starter);
        tokio::pin!(start);
        if start_first {
            poll_room_operation_to_gate(start.as_mut(), &gate).await;
        }
        let lifecycle = server.connection_manager.client_lifecycle(&joiner).unwrap();
        let attempts = lifecycle.lock_attempt_count_for_test();
        let joining_server = Arc::clone(&server);
        let join = tokio::spawn(async move {
            joining_server
                .handle_join_room(
                    &joiner,
                    "join-start-contention".into(),
                    Some("JOIN08".into()),
                    "Joiner".into(),
                    None,
                    None,
                    None,
                    None,
                    Some(true),
                )
                .await;
        });
        /*
         * The owned join runs on this current-thread runtime until it waits
         * at the held room gate. Its lifecycle notification establishes that
         * the worker started; no sleep or transport arrival assumption is used.
         */
        timeout(
            Duration::from_secs(1),
            lifecycle.wait_for_lock_attempt_after_for_test(attempts),
        )
        .await
        .expect("owned join must reach its lifecycle before release");
        if !start_first {
            poll_room_operation_to_gate(start.as_mut(), &gate).await;
        }
        assert_eq!(server.get_client_room(&joiner).await, None);
        assert_eq!(
            server
                .database
                .get_room_by_id(&room_id)
                .await
                .unwrap()
                .unwrap()
                .players
                .len(),
            2
        );
        for messages in [
            &mut starter_messages,
            &mut member_messages,
            &mut joiner_messages,
        ] {
            let pending = messages.try_recv();
            assert!(
                matches!(pending, Err(mpsc::error::TryRecvError::Empty)),
                "unexpected frame in start-first={start_first} history: {pending:?}"
            );
        }
        drop(gate);
        let (_, joined) = timeout(Duration::from_secs(1), async { tokio::join!(start, join) })
            .await
            .expect("join and start must finish after room gate release");
        joined.unwrap();

        /*
         * The actor baseline names exactly the committed membership and keeps
         * the new member unready in either serialization.
         */
        let baseline = recv(&mut joiner_messages).await;
        let ServerMessage::RoomJoined(snapshot) = baseline.as_ref() else {
            panic!("joiner expected RoomJoined, received {baseline:?}");
        };
        assert_eq!(
            snapshot
                .current_players
                .iter()
                .map(|p| p.id)
                .collect::<BTreeSet<_>>(),
            everyone
        );
        assert_eq!(
            snapshot
                .ready_players
                .iter()
                .copied()
                .collect::<BTreeSet<_>>(),
            incumbents
        );
        assert!(
            !snapshot
                .current_players
                .iter()
                .find(|p| p.id == joiner)
                .unwrap()
                .is_ready
        );
        assert_eq!(
            snapshot.lobby_state,
            if start_first {
                LobbyState::Finalized
            } else {
                LobbyState::Lobby
            }
        );

        let mut initial_generation = None;
        for (recipient, messages) in [
            (starter, &mut starter_messages),
            (member, &mut member_messages),
        ] {
            if start_first {
                match recv(messages).await.as_ref() {
                    ServerMessage::GameStarting { peer_connections } => {
                        assert_eq!(
                            peer_connections
                                .iter()
                                .map(|p| p.player_id)
                                .collect::<BTreeSet<_>>(),
                            incumbents
                        );
                    }
                    other => panic!("expected original GameStarting, received {other:?}"),
                }
                let generation =
                    mesh_plan_generation(recv(messages).await.as_ref(), recipient, &incumbents);
                assert_eq!(*initial_generation.get_or_insert(generation), generation);
            }
            match recv(messages).await.as_ref() {
                ServerMessage::PlayerJoined { player } => {
                    assert_eq!(player.id, joiner);
                    assert!(!player.is_ready);
                    assert_eq!(player.epoch, Some(1));
                }
                other => panic!("expected join publication, received {other:?}"),
            }
        }
        if !start_first {
            assert!(matches!(
                recv(&mut starter_messages).await.as_ref(),
                ServerMessage::Error {
                    error_code: Some(ErrorCode::GameStartNotReady),
                    ..
                }
            ));
            for messages in [
                &mut starter_messages,
                &mut member_messages,
                &mut joiner_messages,
            ] {
                let pending = messages.try_recv();
                assert!(
                    matches!(pending, Err(mpsc::error::TryRecvError::Empty)),
                    "unexpected frame after start rejection: {pending:?}"
                );
            }
            server.handle_player_ready(&joiner).await;
            for messages in [
                &mut starter_messages,
                &mut member_messages,
                &mut joiner_messages,
            ] {
                match recv(messages).await.as_ref() {
                    ServerMessage::LobbyStateChanged {
                        ready_players,
                        all_ready,
                        ..
                    } => {
                        assert!(*all_ready);
                        assert_eq!(
                            ready_players.iter().copied().collect::<BTreeSet<_>>(),
                            everyone
                        );
                    }
                    other => panic!("expected recovered readiness, received {other:?}"),
                }
            }
            server.handle_start_game(&starter).await;
            for messages in [
                &mut starter_messages,
                &mut member_messages,
                &mut joiner_messages,
            ] {
                match recv(messages).await.as_ref() {
                    ServerMessage::GameStarting { peer_connections } => {
                        assert_eq!(
                            peer_connections
                                .iter()
                                .map(|p| p.player_id)
                                .collect::<BTreeSet<_>>(),
                            everyone
                        );
                    }
                    other => panic!("expected recovered GameStarting, received {other:?}"),
                }
            }
        }
        let mut final_generation = None;
        for (recipient, messages) in [
            (starter, &mut starter_messages),
            (member, &mut member_messages),
            (joiner, &mut joiner_messages),
        ] {
            let generation =
                mesh_plan_generation(recv(messages).await.as_ref(), recipient, &everyone);
            assert_eq!(*final_generation.get_or_insert(generation), generation);
            if let Some(initial) = initial_generation {
                assert_ne!(generation, initial);
            }
            let pending = messages.try_recv();
            assert!(
                matches!(pending, Err(mpsc::error::TryRecvError::Empty)),
                "unexpected frame in start-first={start_first} history: {pending:?}"
            );
        }
        let stored = server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.lobby_state, LobbyState::Finalized);
        assert_eq!(
            stored.players.keys().copied().collect::<BTreeSet<_>>(),
            everyone
        );
        let expected_ready = if start_first { incumbents } else { everyone };
        assert_eq!(
            stored
                .ready_players
                .iter()
                .copied()
                .collect::<BTreeSet<_>>(),
            expected_ready
        );
        assert_eq!(
            server
                .room_coordinator
                .current_ready_players(&room_id)
                .await
                .into_iter()
                .collect::<BTreeSet<_>>(),
            expected_ready
        );
    }
}

// Exercise both room gate orders without a wall-clock performance deadline.
#[tokio::test(start_paused = true)]
async fn concurrent_leave_and_start_publish_exact_membership_in_both_orders() {
    use std::collections::BTreeSet;

    fn assert_game_members(message: &ServerMessage, members: &BTreeSet<PlayerId>) {
        let ServerMessage::GameStarting { peer_connections } = message else {
            panic!("expected GameStarting, received {message:?}");
        };
        assert_eq!(peer_connections.len(), members.len());
        assert_eq!(
            peer_connections
                .iter()
                .map(|p| p.player_id)
                .collect::<BTreeSet<_>>(),
            *members
        );
    }

    fn assert_mesh_members(
        message: &ServerMessage,
        recipient: PlayerId,
        members: &BTreeSet<PlayerId>,
    ) -> crate::protocol::SessionGeneration {
        let ServerMessage::SessionPlan(plan) = message else {
            panic!("expected SessionPlan, received {message:?}");
        };
        assert_eq!(plan.topology, Topology::Mesh);
        assert_eq!(plan.transport, Transport::WebRtc);
        assert_eq!(plan.peers.len(), members.len() - 1);
        assert_eq!(
            plan.peers
                .iter()
                .map(|p| p.player_id)
                .collect::<BTreeSet<_>>(),
            members
                .iter()
                .copied()
                .filter(|id| *id != recipient)
                .collect()
        );
        for peer in &plan.peers {
            assert_eq!(peer.initiate, recipient < peer.player_id);
        }
        plan.generation
    }

    for start_first in [true, false] {
        let server = create_test_server_with_session(mesh_session_config()).await;
        let (starter, mut starter_messages) = register_client(&server).await;
        let (member, mut member_messages) = register_client(&server).await;
        let (leaver, mut leaver_messages) = register_client(&server).await;
        for (id, name) in [(starter, "Starter"), (member, "Member"), (leaver, "Leaver")] {
            server.set_client_protocol(&id, v3_webrtc());
            server
                .handle_join_room(
                    &id,
                    "leave-start-contention".into(),
                    Some("LEAV08".into()),
                    name.into(),
                    Some(3),
                    Some(false),
                    None,
                    None,
                    None,
                )
                .await;
        }
        for id in [starter, member, leaver] {
            server.handle_player_ready(&id).await;
        }
        for messages in [
            &mut starter_messages,
            &mut member_messages,
            &mut leaver_messages,
        ] {
            drain_pending(messages);
        }
        let room_id = server.get_client_room(&starter).await.unwrap();
        let everyone = BTreeSet::from([starter, member, leaver]);
        let remaining = BTreeSet::from([starter, member]);
        let leaver_lifecycle = server.connection_manager.client_lifecycle(&leaver).unwrap();
        let _leaver_lifecycle_guard = leaver_lifecycle.lock().await;
        let gate = server
            .message_coordinator
            .lock_room_event_mutation(&room_id)
            .await;
        let start = server.handle_start_game(&starter);
        tokio::pin!(start);
        if start_first {
            poll_room_operation_to_gate(start.as_mut(), &gate).await;
        }
        let leave = server.leave_room_locked(&leaver, true);
        tokio::pin!(leave);
        assert!(futures_util::poll!(&mut leave).is_pending());
        if !start_first {
            poll_room_operation_to_gate(start.as_mut(), &gate).await;
        }
        assert_eq!(server.get_client_room(&leaver).await, Some(room_id));
        assert_eq!(
            server
                .database
                .get_room_by_id(&room_id)
                .await
                .unwrap()
                .unwrap()
                .players
                .keys()
                .copied()
                .collect::<BTreeSet<_>>(),
            everyone
        );
        for messages in [
            &mut starter_messages,
            &mut member_messages,
            &mut leaver_messages,
        ] {
            let received = messages.try_recv();
            assert!(matches!(received, Err(mpsc::error::TryRecvError::Empty)));
        }
        drop(gate);
        timeout(Duration::from_secs(1), async { tokio::join!(start, leave) })
            .await
            .expect("leave and start must finish after room gate release");

        let mut original_generation = None;
        if start_first {
            for (recipient, messages) in [
                (starter, &mut starter_messages),
                (member, &mut member_messages),
                (leaver, &mut leaver_messages),
            ] {
                assert_game_members(recv(messages).await.as_ref(), &everyone);
                let generation =
                    assert_mesh_members(recv(messages).await.as_ref(), recipient, &everyone);
                assert_eq!(*original_generation.get_or_insert(generation), generation);
            }
        }
        assert!(matches!(
            recv(&mut leaver_messages).await.as_ref(),
            ServerMessage::RoomLeft
        ));
        let mut final_generation = None;
        for (recipient, messages) in [
            (starter, &mut starter_messages),
            (member, &mut member_messages),
        ] {
            match recv(messages).await.as_ref() {
                ServerMessage::PlayerLeft { player_id, .. } => assert_eq!(*player_id, leaver),
                other => panic!("expected PlayerLeft before current plan, received {other:?}"),
            }
            if !start_first {
                assert_game_members(recv(messages).await.as_ref(), &remaining);
                let generation =
                    assert_mesh_members(recv(messages).await.as_ref(), recipient, &remaining);
                assert_eq!(*final_generation.get_or_insert(generation), generation);
            }
        }
        let active = server.active_session_plan(&room_id).unwrap();
        assert_eq!(active.topology, Topology::Mesh);
        assert_eq!(active.transport, Transport::WebRtc);
        assert_eq!(active.host, None);
        for messages in [
            &mut starter_messages,
            &mut member_messages,
            &mut leaver_messages,
        ] {
            let received = messages.try_recv();
            assert!(matches!(received, Err(mpsc::error::TryRecvError::Empty)));
        }
        assert_eq!(server.get_client_room(&leaver).await, None);
        let stored = server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.lobby_state, LobbyState::Finalized);
        assert_eq!(
            stored.players.keys().copied().collect::<BTreeSet<_>>(),
            remaining
        );
        assert_eq!(
            stored
                .ready_players
                .iter()
                .copied()
                .collect::<BTreeSet<_>>(),
            remaining
        );
        assert_eq!(
            server
                .room_coordinator
                .current_ready_players(&room_id)
                .await
                .into_iter()
                .collect::<BTreeSet<_>>(),
            remaining
        );
    }
}

/// Join and ready three players, end the last one's connection without its
/// teardown, and start the game up to the refused first attempt.
async fn start_beside_a_dead_connection() -> (
    Arc<EnhancedGameServer>,
    [PlayerId; 3],
    [mpsc::Receiver<Arc<ServerMessage>>; 2],
    tokio::task::JoinHandle<()>,
) {
    let server = create_test_server().await;
    let (starter, mut starter_messages) = register_client(&server).await;
    let (member, mut member_messages) = register_client(&server).await;
    let (dead, dead_messages) = register_client(&server).await;
    for (id, name) in [(starter, "Starter"), (member, "Member"), (dead, "Dead")] {
        server
            .handle_join_room(
                &id,
                "dead-start".into(),
                Some("DEAD08".into()),
                name.into(),
                Some(3),
                Some(false),
                None,
                None,
                None,
            )
            .await;
    }
    for id in [starter, member, dead] {
        server.handle_player_ready(&id).await;
    }
    drain_pending(&mut starter_messages);
    drain_pending(&mut member_messages);
    drop(dead_messages);

    let room = server.get_client_room(&starter).await.unwrap();
    let start = tokio::spawn({
        let server = Arc::clone(&server);
        async move { server.handle_start_game(&starter).await }
    });
    let mut attempted = false;
    for _ in 0..10_000 {
        let routed = server
            .message_coordinator
            .routed_player_ids(&room)
            .await
            .unwrap()
            .unwrap();
        if !routed.contains(&dead) {
            attempted = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(attempted, "the first attempt must find the dead connection");
    (
        server,
        [starter, member, dead],
        [starter_messages, member_messages],
        start,
    )
}

/// #2165: a player whose connection ends during a start must not cancel the
/// start for the players that stay.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn start_continues_without_a_member_whose_connection_ends() {
    let (server, [starter, member, dead], receivers, start) =
        start_beside_a_dead_connection().await;
    server.unregister_client(&dead).await;
    start.await.unwrap();

    let expected = std::collections::BTreeSet::from([starter, member]);
    for mut messages in receivers {
        assert!(matches!(
            recv(&mut messages).await.as_ref(),
            ServerMessage::PlayerLeft { player_id, .. } if *player_id == dead
        ));
        match recv(&mut messages).await.as_ref() {
            ServerMessage::GameStarting { peer_connections } => assert_eq!(
                peer_connections
                    .iter()
                    .map(|peer| peer.player_id)
                    .collect::<std::collections::BTreeSet<_>>(),
                expected
            ),
            other => panic!("expected GameStarting, got {other:?}"),
        }
        assert_silent(&mut messages).await;
    }
}

/// #2165: each new attempt uses the readiness of that moment, and the room
/// stays usable between two attempts.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn start_checks_readiness_again_after_a_roster_change() {
    let (server, [_, member, dead], [mut starter_messages, _member_messages], start) =
        start_beside_a_dead_connection().await;
    server.handle_player_ready(&member).await;
    server.unregister_client(&dead).await;
    start.await.unwrap();

    expect_lobby_state_changed(&mut starter_messages, false, "the starter").await;
    assert!(matches!(
        recv(&mut starter_messages).await.as_ref(),
        ServerMessage::PlayerLeft { player_id, .. } if *player_id == dead
    ));
    assert!(matches!(
        recv(&mut starter_messages).await.as_ref(),
        ServerMessage::Error {
            error_code: Some(ErrorCode::GameStartNotReady),
            ..
        }
    ));
    assert_silent(&mut starter_messages).await;
}

/// #2165: a seat that no teardown removes ends the start after a limited time.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn start_gives_up_when_a_dead_member_keeps_its_seat() {
    let begin = tokio::time::Instant::now();
    let (_server, _, [mut starter_messages, mut member_messages], start) =
        start_beside_a_dead_connection().await;
    start.await.unwrap();

    let limit = crate::websocket::registered_connection_shutdown_settle_timeout();
    let waited = begin.elapsed();
    assert!(
        waited >= limit && waited < limit + Duration::from_secs(1),
        "the start waited {waited:?}"
    );
    assert!(matches!(
        recv(&mut starter_messages).await.as_ref(),
        ServerMessage::Error {
            error_code: Some(ErrorCode::InternalError),
            ..
        }
    ));
    assert_silent(&mut starter_messages).await;
    assert_silent(&mut member_messages).await;
}

/// #2165: a start that waits for the next attempt must not hold up the
/// teardown of its own socket.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_cancels_a_start_between_two_attempts() {
    let begin = tokio::time::Instant::now();
    let (server, [starter, _, _], [mut starter_messages, mut member_messages], start) =
        start_beside_a_dead_connection().await;
    server
        .connection_manager
        .close_signal_for(&starter)
        .unwrap()
        .request_close(crate::coordination::CloseReason::Unregistered);
    start.await.unwrap();

    assert!(begin.elapsed() < Duration::from_secs(1));
    let lifecycle = server
        .connection_manager
        .client_lifecycle(&starter)
        .unwrap();
    drop(
        timeout(Duration::from_secs(1), lifecycle.lock())
            .await
            .expect("the canceled start releases its connection"),
    );
    assert_silent(&mut starter_messages).await;
    assert_silent(&mut member_messages).await;
}

// The successor may start only after the transfer commits under the room gate.
#[tokio::test(start_paused = true)]
async fn concurrent_transfer_and_start_use_committed_authority_in_both_orders() {
    use crate::protocol::{RoomOperationId, RoomOperationResult};
    use std::collections::BTreeSet;

    for transfer_first in [true, false] {
        let server = create_test_server_with_session(SessionConfig {
            default_topology: Topology::Host,
            ..SessionConfig::default()
        })
        .await;
        let (authority, mut authority_messages) = register_client(&server).await;
        let (successor, mut successor_messages) = register_client(&server).await;
        let (observer, mut observer_messages) = register_client(&server).await;
        let members = BTreeSet::from([authority, successor, observer]);
        for (id, name) in [
            (authority, "Authority"),
            (successor, "Successor"),
            (observer, "Observer"),
        ] {
            server.set_client_protocol(
                &id,
                NegotiatedProtocol {
                    version: 3,
                    transports: vec![Transport::Relay, Transport::WebRtc],
                    topologies: vec![Topology::Relay, Topology::Host],
                },
            );
            server
                .handle_join_room(
                    &id,
                    "transfer-start-contention".into(),
                    Some("AUTH08".into()),
                    name.into(),
                    Some(3),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await;
        }
        for id in &members {
            server.handle_player_ready(id).await;
        }
        for messages in [
            &mut authority_messages,
            &mut successor_messages,
            &mut observer_messages,
        ] {
            drain_pending(messages);
        }
        let room_id = server.get_client_room(&authority).await.unwrap();
        let operation_id = RoomOperationId::new_v4();
        let gate = server
            .message_coordinator
            .lock_room_event_mutation(&room_id)
            .await;
        let transfer =
            server.handle_transfer_authority_operation(&authority, operation_id, successor);
        let start = server.handle_start_game(&successor);
        tokio::pin!(transfer, start);
        if transfer_first {
            assert!(futures_util::poll!(&mut transfer).is_pending());
            poll_room_operation_to_gate(start.as_mut(), &gate).await;
        } else {
            poll_room_operation_to_gate(start.as_mut(), &gate).await;
            assert!(futures_util::poll!(&mut transfer).is_pending());
        }
        let before = server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.authority_player, Some(authority));
        assert_ne!(before.lobby_state, LobbyState::Finalized);
        assert!(server.active_session_plan(&room_id).is_none());
        for messages in [
            &mut authority_messages,
            &mut successor_messages,
            &mut observer_messages,
        ] {
            let pending = messages.try_recv();
            assert!(
                matches!(pending, Err(mpsc::error::TryRecvError::Empty)),
                "unexpected room publication: {pending:?}"
            );
        }
        drop(gate);
        timeout(Duration::from_secs(1), async {
            tokio::join!(transfer, start)
        })
        .await
        .expect("transfer and start finish after gate release");

        // The private refusal and the room event have no relative-order contract.
        let mut successor_authority = None;
        if !transfer_first {
            let first = recv(&mut successor_messages).await;
            let second = recv(&mut successor_messages).await;
            let (refusal, authority_event) =
                if matches!(first.as_ref(), ServerMessage::Error { .. }) {
                    (first, second)
                } else {
                    (second, first)
                };
            assert!(matches!(
                refusal.as_ref(),
                ServerMessage::Error {
                    error_code: Some(ErrorCode::GameStartForbidden),
                    ..
                }
            ));
            successor_authority = Some(authority_event);
            let rejected = server
                .database
                .get_room_by_id(&room_id)
                .await
                .unwrap()
                .unwrap();
            assert_ne!(rejected.lobby_state, LobbyState::Finalized);
            assert!(server.active_session_plan(&room_id).is_none());
        }
        for (recipient, messages) in [
            (authority, &mut authority_messages),
            (successor, &mut successor_messages),
            (observer, &mut observer_messages),
        ] {
            let authority_event = if recipient == successor {
                match successor_authority.take() {
                    Some(event) => event,
                    None => recv(messages).await,
                }
            } else {
                recv(messages).await
            };
            match authority_event.as_ref() {
                ServerMessage::AuthorityChanged {
                    authority_player,
                    you_are_authority,
                } => {
                    assert_eq!(*authority_player, Some(successor));
                    assert_eq!(*you_are_authority, recipient == successor);
                }
                other => panic!("expected committed authority before game start, got {other:?}"),
            }
            if recipient == authority {
                match recv(messages).await.as_ref() {
                    ServerMessage::RoomOperationResult {
                        operation_id: actual,
                        result,
                    } => {
                        assert_eq!(*actual, operation_id);
                        assert!(
                            matches!(result.as_ref(), RoomOperationResult::AuthorityTransferred { player_id } if *player_id == successor)
                        );
                    }
                    other => panic!("expected correlated transfer result, got {other:?}"),
                }
            }
        }
        if !transfer_first {
            for messages in [
                &mut authority_messages,
                &mut successor_messages,
                &mut observer_messages,
            ] {
                let pending = messages.try_recv();
                assert!(
                    matches!(pending, Err(mpsc::error::TryRecvError::Empty)),
                    "unexpected room publication: {pending:?}"
                );
            }
            server.handle_start_game(&successor).await;
        }
        let mut generation = None;
        for (recipient, messages) in [
            (authority, &mut authority_messages),
            (successor, &mut successor_messages),
            (observer, &mut observer_messages),
        ] {
            match recv(messages).await.as_ref() {
                ServerMessage::GameStarting { peer_connections } => {
                    assert_eq!(peer_connections.len(), members.len());
                    assert_eq!(
                        peer_connections
                            .iter()
                            .map(|p| p.player_id)
                            .collect::<BTreeSet<_>>(),
                        members
                    );
                    for peer in peer_connections {
                        assert_eq!(peer.is_authority, peer.player_id == successor);
                    }
                }
                other => panic!("expected GameStarting, got {other:?}"),
            }
            match recv(messages).await.as_ref() {
                ServerMessage::SessionPlan(plan) => {
                    assert_eq!(plan.topology, Topology::Host);
                    assert_eq!(plan.transport, Transport::WebRtc);
                    assert_eq!(plan.host, Some(successor));
                    assert_eq!(*generation.get_or_insert(plan.generation), plan.generation);
                    let expected_peers = if recipient == successor {
                        BTreeSet::from([authority, observer])
                    } else {
                        BTreeSet::from([successor])
                    };
                    assert_eq!(plan.peers.len(), expected_peers.len());
                    assert_eq!(
                        plan.peers
                            .iter()
                            .map(|p| p.player_id)
                            .collect::<BTreeSet<_>>(),
                        expected_peers
                    );
                    assert!(plan
                        .peers
                        .iter()
                        .all(|p| p.initiate == (recipient != successor)));
                }
                other => panic!("expected host SessionPlan, got {other:?}"),
            }
            let pending = messages.try_recv();
            assert!(
                matches!(pending, Err(mpsc::error::TryRecvError::Empty)),
                "unexpected room publication: {pending:?}"
            );
        }
        let stored = server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.authority_player, Some(successor));
        assert_eq!(stored.lobby_state, LobbyState::Finalized);
        assert_eq!(
            stored.players.keys().copied().collect::<BTreeSet<_>>(),
            members
        );
        for player in stored.players.values() {
            assert_eq!(player.is_authority, player.id == successor);
        }
        assert_eq!(
            stored
                .ready_players
                .iter()
                .copied()
                .collect::<BTreeSet<_>>(),
            members
        );
        assert_eq!(
            server
                .room_coordinator
                .current_ready_players(&room_id)
                .await
                .into_iter()
                .collect::<BTreeSet<_>>(),
            members
        );
        assert_eq!(
            server.active_session_plan(&room_id).unwrap().host,
            Some(successor)
        );
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn concurrent_direct_endpoint_and_start_publish_consistent_generations() {
    use crate::protocol::{ConnectionInfo, DirectEndpoint};
    use std::collections::BTreeSet;

    for start_first in [false, true] {
        let server = create_test_server_with_session(SessionConfig {
            default_topology: Topology::Host,
            enable_webrtc: false,
            enable_direct: true,
            ..SessionConfig::default()
        })
        .await;
        let (host, mut host_messages) = register_client(&server).await;
        let (starter, mut starter_messages) = register_client(&server).await;
        for (id, name) in [(host, "Host"), (starter, "Starter")] {
            server.set_client_protocol(
                &id,
                NegotiatedProtocol {
                    version: 3,
                    transports: vec![Transport::Relay, Transport::Direct],
                    topologies: vec![Topology::Relay, Topology::Host],
                },
            );
            server
                .handle_join_room(
                    &id,
                    "endpoint-start-contention".into(),
                    Some("DIR484".into()),
                    name.into(),
                    Some(2),
                    Some(false),
                    None,
                    None,
                    None,
                )
                .await;
            server.handle_player_ready(&id).await;
        }
        let old = ConnectionInfo::Direct {
            host: "192.0.2.10".into(),
            port: 7000,
        };
        let replacement = ConnectionInfo::Direct {
            host: "192.0.2.20".into(),
            port: 8000,
        };
        server
            .handle_provide_connection_info(&host, old.clone())
            .await;
        drain_pending(&mut host_messages);
        drain_pending(&mut starter_messages);
        let room_id = server.get_client_room(&host).await.unwrap();
        let gate = server
            .message_coordinator
            .lock_room_event_mutation(&room_id)
            .await;
        let start = server.handle_start_game(&starter);
        tokio::pin!(start);
        if start_first {
            poll_room_operation_to_gate(start.as_mut(), &gate).await;
        }
        let lifecycle = server.connection_manager.client_lifecycle(&host).unwrap();
        let updating_server = Arc::clone(&server);
        let updated = replacement.clone();
        let update = tokio::spawn(async move {
            updating_server
                .handle_provide_connection_info(&host, updated)
                .await;
        });
        timeout(Duration::from_secs(1), async {
            loop {
                let probe = lifecycle.lock();
                tokio::pin!(probe);
                if futures_util::poll!(&mut probe).is_pending() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("endpoint update must hold its lifecycle at the room gate");
        if !start_first {
            poll_room_operation_to_gate(start.as_mut(), &gate).await;
        }
        let before = server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.lobby_state, LobbyState::Lobby);
        assert!(server.active_session_plan(&room_id).is_none());
        assert_eq!(
            before.players[&host]
                .connection_info
                .as_deref()
                .and_then(DirectEndpoint::from_connection_info),
            DirectEndpoint::from_connection_info(&old),
        );
        drop(gate);
        let (_, updated) = timeout(Duration::from_secs(1), async {
            tokio::join!(start, update)
        })
        .await
        .expect("start and endpoint update must finish after room gate release");
        updated.unwrap();

        let initial_endpoint = if start_first { &old } else { &replacement };
        let mut initial_generation = None;
        let mut final_generation = None;
        for (recipient, messages) in [(host, &mut host_messages), (starter, &mut starter_messages)]
        {
            match recv(messages).await.as_ref() {
                ServerMessage::GameStarting { peer_connections } => {
                    assert_eq!(
                        peer_connections
                            .iter()
                            .map(|peer| peer.player_id)
                            .collect::<BTreeSet<_>>(),
                        BTreeSet::from([host, starter]),
                    );
                    let host_info = peer_connections
                        .iter()
                        .find(|peer| peer.player_id == host)
                        .unwrap();
                    assert_eq!(
                        host_info
                            .connection_info
                            .as_ref()
                            .and_then(DirectEndpoint::from_connection_info),
                        DirectEndpoint::from_connection_info(initial_endpoint),
                    );
                }
                other => panic!("expected game start, got {other:?}"),
            }
            for (index, expected_endpoint) in std::iter::once(initial_endpoint)
                .chain(start_first.then_some(&replacement))
                .enumerate()
            {
                match recv(messages).await.as_ref() {
                    ServerMessage::SessionPlan(plan) => {
                        assert_eq!(plan.topology, Topology::Host);
                        assert_eq!(plan.transport, Transport::Direct);
                        assert_eq!(plan.host, Some(host));
                        assert_eq!(
                            plan.direct_endpoint,
                            DirectEndpoint::from_connection_info(expected_endpoint)
                        );
                        assert_eq!(plan.fallback, Transport::Relay);
                        assert!(plan.ice_servers.is_empty());
                        assert_eq!(plan.peers.len(), 1);
                        assert_eq!(
                            plan.peers[0].player_id,
                            if recipient == host { starter } else { host }
                        );
                        assert_eq!(plan.peers[0].initiate, recipient != host);
                        if index == 0 {
                            assert_eq!(
                                *initial_generation.get_or_insert(plan.generation),
                                plan.generation
                            );
                        }
                        if !start_first || index == 1 {
                            assert_eq!(
                                *final_generation.get_or_insert(plan.generation),
                                plan.generation
                            );
                        }
                    }
                    other => panic!("expected direct plan, got {other:?}"),
                }
            }
            let pending = messages.try_recv();
            assert!(
                matches!(pending, Err(mpsc::error::TryRecvError::Empty)),
                "unexpected endpoint/start tail: {pending:?}"
            );
        }
        if start_first {
            assert_ne!(initial_generation, final_generation);
        }
        let stored = server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.lobby_state, LobbyState::Finalized);
        assert_eq!(
            stored.ready_players.into_iter().collect::<BTreeSet<_>>(),
            BTreeSet::from([host, starter])
        );
        assert_eq!(
            stored.players[&host]
                .connection_info
                .as_deref()
                .and_then(DirectEndpoint::from_connection_info),
            DirectEndpoint::from_connection_info(&replacement)
        );
        let active = server.active_session_plan(&room_id).unwrap();
        assert_eq!(active.topology, Topology::Host);
        assert_eq!(active.transport, Transport::Direct);
        assert_eq!(active.host, Some(host));
    }
}

/// Keep readiness flags and snapshot records exact across lookup boundaries (#1444).
#[test]
fn snapshot_readiness_preserves_identity_metadata_and_ready_order() {
    for count in [
        0, 2, 16, 31, 32, 33, 63, 64, 65, 127, 128, 129, 255, 256, 512,
    ] {
        for ready_count in [0, 1, 31, 32, 33, 63, 64, 65, 127, 128, 129, 255, 256, 512] {
            let mut players: Vec<_> = (0..count)
                .map(|index| {
                    let mut player = player_info(PlayerId::from_u128(index + 1), "雪");
                    player.is_ready = index % 2 == 0;
                    player.is_authority = index % 2 == 1;
                    player.region_id = format!("region-{index}");
                    player.epoch = Some(7);
                    player.seq = Some(11);
                    player
                })
                .collect();
            players.reverse();
            if players.len() > 2 {
                players.rotate_left(2);
            }
            let ready: Vec<_> = (0..ready_count)
                .rev()
                .map(|index| match index {
                    1 => PlayerId::from_u128(1),
                    2 => PlayerId::from_u128(999),
                    _ => PlayerId::from_u128(index + 1),
                })
                .collect();
            let unchanged_ready = ready.clone();
            // Keep the oracle independent of the production sort/scan without
            // repeating a quadratic membership scan under Miri.
            let ready_ids: std::collections::HashSet<_> = ready.iter().copied().collect();
            let mut expected = players.clone();
            for player in &mut expected {
                player.is_ready = ready_ids.contains(&player.id);
            }
            super::ready_state::apply_snapshot_readiness(&mut players, &ready);
            assert_eq!(players.len(), expected.len());
            for (actual, expected) in players.iter().zip(&expected) {
                // Compare every field directly. New fields must join this check.
                let PlayerInfo {
                    id,
                    name,
                    is_authority,
                    is_ready,
                    connected_at,
                    connection_info,
                    epoch,
                    seq,
                    sender_index,
                    game_data_codecs,
                    game_data_format,
                    region_id,
                } = actual;
                assert_eq!(
                    (
                        id,
                        name,
                        is_authority,
                        is_ready,
                        connected_at,
                        connection_info,
                        epoch,
                        seq,
                        sender_index,
                        game_data_codecs,
                        game_data_format,
                        region_id,
                    ),
                    (
                        &expected.id,
                        &expected.name,
                        &expected.is_authority,
                        &expected.is_ready,
                        &expected.connected_at,
                        &expected.connection_info,
                        &expected.epoch,
                        &expected.seq,
                        &expected.sender_index,
                        &expected.game_data_codecs,
                        &expected.game_data_format,
                        &expected.region_id,
                    ),
                    "members={count}, ready={ready_count}"
                );
            }
            assert_eq!(
                players
                    .iter()
                    .map(|player| &player.region_id)
                    .collect::<Vec<_>>(),
                expected
                    .iter()
                    .map(|player| &player.region_id)
                    .collect::<Vec<_>>()
            );
            assert_eq!(ready, unchanged_ready);
        }
    }
}

/// #1549: Classify a stale assigned start as a member refusal, preserving the live lobby.
#[tokio::test]
async fn start_game_with_a_missing_assigned_seat_reports_forbidden() {
    let server = create_test_server().await;
    let (member, mut member_messages) = register_client(&server).await;
    let (departed, mut departed_messages) = register_client(&server).await;
    let room = server
        .database
        .create_room(
            "stale-start-wire".into(),
            None,
            4,
            false,
            member,
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    server
        .database
        .add_player_to_room(&room.id, player_info(departed, "Departed"))
        .await
        .unwrap();
    for player in [member, departed] {
        server
            .connection_manager
            .assign_client_to_room(&player, room.id)
            .await;
    }
    server.handle_player_ready(&member).await;
    drain_pending(&mut member_messages);
    drain_pending(&mut departed_messages);
    server
        .database
        .remove_player_from_room(&room.id, &departed)
        .await
        .unwrap();
    server.handle_start_game(&departed).await;
    let refusal = recv(&mut departed_messages).await;
    assert!(matches!(refusal.as_ref(), ServerMessage::Error {
        error_code: Some(ErrorCode::GameStartForbidden), message,
    } if message.contains("current member")));
    let pending = member_messages.try_recv();
    assert!(matches!(pending, Err(mpsc::error::TryRecvError::Empty)));
    assert_ne!(
        server
            .database
            .get_room_lobby_state(&room.id)
            .await
            .unwrap(),
        Some(LobbyState::Finalized)
    );
    assert_eq!(
        server
            .room_coordinator
            .current_ready_players(&room.id)
            .await,
        vec![member]
    );
}
