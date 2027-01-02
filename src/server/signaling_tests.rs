//! Handler tests for the P2 targeted signal relay (`signaling.rs`).
//!
//! Mirrors the `message_router_tests` harness: register clients, set their
//! negotiated protocol, drive targeted signaling and phased membership
//! publication, and assert on what each client receives. Covers relay security,
//! glare determinism, reconnect plans, transport-status fan-out, and v2 gating.

use crate::config::{
    CoordinationConfig, MetricsConfig, ProtocolConfig, RelayTypeConfig, SessionConfig,
    TransportSecurityConfig, TurnConfig, WebSocketConfig,
};
use crate::database::{DatabaseConfig, GameDatabase, InMemoryDatabase};
use crate::distributed::InMemoryDistributedLock;
use crate::protocol::{
    ClientMessage, ConnectionInfo, ErrorCode, IceServer, LobbyState, PlayerId, PlayerInfo,
    ServerMessage, Topology, Transport,
};
use crate::rate_limit::RateLimitConfig;
use crate::server::{EnhancedGameServer, NegotiatedProtocol, ServerConfig};
use serde_json::json;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};

use super::session_policy::ActiveSessionPlan;
use super::InMemoryMessageCoordinator;
use super::MessageCoordinator;
use crate::session_member::local_initiates;

const STATIC_STUN_URL: &str = "stun:static.example.com:3478";
const TURN_STUN_URL: &str = "stun:stun.l.google.com:19302";
const TURN_URL: &str = "turn:turn.example.com:3478";
const TURN_CREDENTIAL_TTL_SECS: u64 = 3600;

/// Allocate a unique loopback address per registered client so tests never
/// collide on the same `SocketAddr`.
static PORT: AtomicU16 = AtomicU16::new(52000);

fn next_addr() -> SocketAddr {
    let port = PORT.fetch_add(1, Ordering::Relaxed);
    format!("127.0.0.1:{port}").parse().expect("valid addr")
}

async fn create_test_server() -> Arc<EnhancedGameServer> {
    create_test_server_with_signals(600).await
}

async fn create_test_server_with_config(config: ServerConfig) -> Arc<EnhancedGameServer> {
    EnhancedGameServer::new(
        config,
        ProtocolConfig::default(),
        RelayTypeConfig::default(),
        SessionConfig::default(),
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

async fn create_test_server_with_signals(max_signals: u32) -> Arc<EnhancedGameServer> {
    create_test_server_with_signal_limits(max_signals, 60).await
}

async fn create_test_server_with_signal_limits(
    max_signals: u32,
    max_signal_errors: u32,
) -> Arc<EnhancedGameServer> {
    create_test_server_with_signal_policy(max_signals, max_signal_errors, 16384).await
}

/// Build a server with full control over the per-connection signal budget AND
/// the serialized-payload size cap (`security.max_signal_bytes`).
async fn create_test_server_with_signal_policy(
    max_signals: u32,
    max_signal_errors: u32,
    max_signal_bytes: usize,
) -> Arc<EnhancedGameServer> {
    let config = ServerConfig {
        max_signal_bytes,
        rate_limit_config: RateLimitConfig {
            max_signals,
            max_signal_errors,
            ..RateLimitConfig::default()
        },
        ..ServerConfig::default()
    };
    create_test_server_with_config(config).await
}

/// Build a server whose session policy is the given `SessionConfig`, so the
/// finalization-gated late-join path can resolve to a non-relay topology.
async fn create_test_server_with_session(session: SessionConfig) -> Arc<EnhancedGameServer> {
    create_test_server_with_session_and_turn(session, TurnConfig::default()).await
}

/// Build a server with the given session **and** TURN config, so the late-join
/// ICE-minting path can be exercised with active TURN credentials.
async fn create_test_server_with_session_and_turn(
    session: SessionConfig,
    turn: TurnConfig,
) -> Arc<EnhancedGameServer> {
    EnhancedGameServer::new(
        ServerConfig::default(),
        ProtocolConfig::default(),
        RelayTypeConfig::default(),
        session,
        turn,
        DatabaseConfig::InMemory,
        MetricsConfig::default(),
        CoordinationConfig::default(),
        TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("failed to construct test server")
}

/// Record `room_id`'s sticky session decision directly, isolating membership
/// refresh from finalize emission (which is covered by `session_policy_tests`).
fn store_active_plan(
    server: &EnhancedGameServer,
    room_id: uuid::Uuid,
    topology: Topology,
    transport: Transport,
    host: Option<PlayerId>,
) {
    server.active_session_plans.insert(
        room_id,
        ActiveSessionPlan {
            topology,
            transport,
            host,
        },
    );
}

async fn create_db_room(server: &EnhancedGameServer, owner: PlayerId) -> uuid::Uuid {
    create_db_room_with_max(server, owner, 8).await
}

async fn create_db_room_with_max(
    server: &EnhancedGameServer,
    owner: PlayerId,
    max_players: u8,
) -> uuid::Uuid {
    server
        .database
        .create_room(
            "webrtc-game".to_string(),
            None,
            max_players,
            true,
            owner,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds")
        .id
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

#[test]
fn ice_ordering_fixtures_are_source_distinguishable() {
    assert_ne!(
        STATIC_STUN_URL, TURN_STUN_URL,
        "static and default [turn] STUN fixture URLs must stay distinct so ordering assertions catch swaps"
    );
    assert_eq!(
        TurnConfig::default().stun_urls,
        vec![TURN_STUN_URL.to_string()],
        "late-join signaling fixtures intentionally exercise the default [turn] STUN URL"
    );
}

/// A STUN-only `SessionConfig` preferring `mesh` (so an all-v3+webrtc room
/// resolves to `mesh + webrtc`).
fn mesh_session_config() -> SessionConfig {
    SessionConfig {
        default_topology: Topology::Mesh,
        ice_servers: vec![IceServer {
            urls: vec![STATIC_STUN_URL.to_string()],
            username: None,
            credential: None,
        }],
        ..SessionConfig::default()
    }
}

/// Drive a full (player count == max) room through lobby → all-ready → finalize
/// in the database, so the reconnect path's fresh room read observes
/// `LobbyState::Finalized` and re-pairing engages. `players` must list every
/// member id currently in the room.
async fn finalize_db_room(server: &EnhancedGameServer, room_id: &uuid::Uuid, players: &[PlayerId]) {
    let initial = server
        .database
        .get_room_by_id(room_id)
        .await
        .expect("room lookup before lobby transition")
        .expect("room exists before lobby transition");
    if initial.lobby_state == LobbyState::Waiting {
        server
            .database
            .transition_room_to_lobby(room_id)
            .await
            .expect("transition to lobby");
    }
    for player in players {
        server
            .database
            .toggle_player_ready(room_id, player)
            .await
            .expect("toggle ready");
    }
    let start_snapshot = server
        .database
        .get_room_by_id(room_id)
        .await
        .expect("room lookup")
        .expect("room exists before finalize");
    let expectation = crate::database::FinalizeRoomGameExpectation::from_room(&start_snapshot);
    server
        .database
        .finalize_room_game(room_id, &expectation)
        .await
        .expect("finalize room");
    let room = server
        .database
        .get_room_by_id(room_id)
        .await
        .expect("room lookup")
        .expect("room exists");
    assert_eq!(
        room.lobby_state,
        LobbyState::Finalized,
        "room must reach Finalized for the reconnect re-pairing test"
    );
}

/// Register a client and return its id plus the receiving half of its channel.
async fn register_client(
    server: &EnhancedGameServer,
) -> (PlayerId, mpsc::Receiver<Arc<ServerMessage>>) {
    register_client_with_queue_capacity(server, 16).await
}

async fn register_client_with_queue_capacity(
    server: &EnhancedGameServer,
    capacity: usize,
) -> (PlayerId, mpsc::Receiver<Arc<ServerMessage>>) {
    let (sender, receiver) = mpsc::channel(capacity);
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

struct FinalizedJoinPublicationFixture {
    joiner: PlayerId,
    room: crate::protocol::Room,
    joined_player: PlayerInfo,
    incumbent_rx: mpsc::Receiver<Arc<ServerMessage>>,
    joiner_rx: mpsc::Receiver<Arc<ServerMessage>>,
    reconnect_token: String,
}

async fn register_publication_spectator(
    server: &Arc<EnhancedGameServer>,
    room_id: crate::protocol::RoomId,
) -> mpsc::Receiver<Arc<ServerMessage>> {
    let spectator = PlayerId::new_v4();
    let (tx, mut rx) = mpsc::channel(16);
    server
        .message_coordinator
        .register_local_spectator_with_initial_message_async(
            spectator,
            room_id,
            crate::coordination::ClientDeliveryHandle::new(
                tx,
                crate::coordination::ConnectionCloseSignal::detached(),
            ),
            &|| true,
            None,
            None,
            Box::new(|_| Box::pin(async { Ok(Arc::new(ServerMessage::Pong)) })),
        )
        .await
        .expect("publish observer snapshot and route");
    assert!(matches!(recv(&mut rx).await.as_ref(), ServerMessage::Pong));
    assert!(!server
        .message_coordinator
        .routed_player_ids(&room_id)
        .await
        .unwrap()
        .unwrap()
        .contains(&spectator));
    rx
}

// Issue #1137: personalized plan transactions also publish the public boundary.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn game_start_spectator_gets_public_lifecycle_without_session_plan() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    server.set_client_protocol(&host, v3_webrtc());
    let room_id = create_db_room_with_max(&server, host, 1).await;
    server
        .connection_manager
        .assign_client_to_room(&host, room_id)
        .await;
    server
        .database
        .transition_room_to_lobby(&room_id)
        .await
        .unwrap();
    server.handle_player_ready(&host).await;
    assert!(matches!(
        recv(&mut host_rx).await.as_ref(),
        ServerMessage::LobbyStateChanged { .. }
    ));
    let mut spectator_rx = register_publication_spectator(&server, room_id).await;
    server.handle_start_game(&host).await;
    assert!(matches!(
        recv(&mut spectator_rx).await.as_ref(),
        ServerMessage::GameStarting { .. }
    ));
    assert!(matches!(
        recv(&mut host_rx).await.as_ref(),
        ServerMessage::GameStarting { .. }
    ));
    assert!(matches!(
        recv(&mut host_rx).await.as_ref(),
        ServerMessage::SessionPlan(_)
    ));
    assert_eq!(
        server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap()
            .lobby_state,
        LobbyState::Finalized
    );
    assert_silent(&mut spectator_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn finalized_join_spectator_gets_public_lifecycle_without_session_plan() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_finalized_join_publication(&server).await;
    let mut spectator_rx = register_publication_spectator(&server, fixture.room.id).await;
    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&fixture.room.id)
        .await;
    assert!(
        server
            .publish_finalized_join_membership(
                Arc::new(fixture.room.clone()),
                fixture.joiner,
                fixture.joined_player.clone(),
                guard,
            )
            .await
    );
    assert!(matches!(recv(&mut spectator_rx).await.as_ref(),
        ServerMessage::PlayerJoined { player } if player.id == fixture.joiner));
    assert!(matches!(
        recv(&mut fixture.joiner_rx).await.as_ref(),
        ServerMessage::SessionPlan(_)
    ));
    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::PlayerJoined { .. }
    ));
    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::SessionPlan(_)
    ));
    assert_silent(&mut spectator_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn finalized_reconnect_spectator_gets_public_lifecycle_without_session_plan() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_mesh_reconnect(&server, 16, 16, true).await;
    let mut spectator_rx = register_publication_spectator(&server, fixture.room_id).await;
    assert!(
        server
            .handle_reconnect(
                &fixture.current,
                &fixture.reconnecting,
                &fixture.room_id,
                &fixture.token,
            )
            .await
    );
    assert!(matches!(recv(&mut spectator_rx).await.as_ref(),
        ServerMessage::PlayerReconnected { player_id, .. } if *player_id == fixture.reconnecting));
    assert!(matches!(
        recv(&mut fixture.current_rx).await.as_ref(),
        ServerMessage::Reconnected(_)
    ));
    assert!(matches!(
        recv(&mut fixture.current_rx).await.as_ref(),
        ServerMessage::SessionPlan(_)
    ));
    assert!(matches!(
        recv(&mut fixture.existing_rx).await.as_ref(),
        ServerMessage::PlayerReconnected { .. }
    ));
    assert!(matches!(
        recv(&mut fixture.existing_rx).await.as_ref(),
        ServerMessage::SessionPlan(_)
    ));
    assert_silent(&mut spectator_rx).await;
}

// Issue #1167: observers admitted during absence have no departed metadata cache.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_notification_contains_current_metadata_for_members_and_spectators() {
    for (finalized, ready) in [(false, false), (false, true), (true, false)] {
        let server = create_test_server_with_session(mesh_session_config()).await;
        let mut fixture =
            setup_mesh_reconnect_with_ready(&server, 2, 16, finalized, ready, 2).await;
        let mut spectator_rx = register_publication_spectator(&server, fixture.room_id).await;
        server
            .message_coordinator
            .fail_room_transactions_with_routing_changed_for_test(1);
        assert!(
            server
                .handle_reconnect(
                    &fixture.current,
                    &fixture.reconnecting,
                    &fixture.room_id,
                    &fixture.token
                )
                .await
        );
        let baseline = recv(&mut fixture.current_rx).await;
        let ServerMessage::Reconnected(payload) = baseline.as_ref() else {
            panic!("expected reconnect baseline, got {baseline:?}");
        };
        let player = payload
            .current_players
            .iter()
            .find(|player| player.id == fixture.reconnecting)
            .expect("current baseline contains returning player");
        assert_eq!(
            player.is_ready, ready,
            "the coordinator readiness survives restore"
        );
        for receiver in [&mut fixture.existing_rx, &mut spectator_rx] {
            let notification = recv(receiver).await;
            let wire = serde_json::to_value(notification.as_ref()).unwrap();
            assert_eq!(wire["type"], "PlayerReconnected");
            let expected = serde_json::to_value(player).unwrap();
            for field in ["id", "name", "is_authority", "is_ready", "epoch", "seq"] {
                assert_eq!(
                    wire["data"]["player"][field], expected[field],
                    "observers need current {field} inside the reconnect notification"
                );
            }
        }
    }
}

async fn setup_finalized_join_publication(
    server: &Arc<EnhancedGameServer>,
) -> FinalizedJoinPublicationFixture {
    let (incumbent, incumbent_rx) = register_client(server).await;
    let (joiner, joiner_rx) = register_client(server).await;
    server.set_client_protocol(&incumbent, v3_webrtc());
    server.set_client_protocol(&joiner, v3_webrtc());

    let room_id = create_db_room_with_max(server, incumbent, 2).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(joiner, "joiner"))
        .await
        .expect("add finalized joiner");
    for player_id in [incumbent, joiner] {
        server
            .connection_manager
            .assign_client_to_room(&player_id, room_id)
            .await;
    }
    finalize_db_room(server, &room_id, &[incumbent, joiner]).await;
    store_active_plan(server, room_id, Topology::Mesh, Transport::WebRtc, None);

    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("finalized room lookup")
        .expect("finalized room remains present");
    let stamp = server
        .connection_manager
        .current_relay_stamp_in_room(&joiner, &room_id)
        .expect("joiner has a routed incarnation");
    let mut joined_player = room
        .players
        .get(&joiner)
        .cloned()
        .expect("joiner remains in finalized snapshot");
    joined_player.epoch = Some(stamp.epoch);
    joined_player.seq = Some(stamp.seq);
    let reconnect_token = server
        .pre_issue_reconnection_token_for(&joiner, room_id)
        .await
        .expect("v3 finalized joiner receives a reconnect token");

    FinalizedJoinPublicationFixture {
        joiner,
        room,
        joined_player,
        incumbent_rx,
        joiner_rx,
        reconnect_token,
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn finalized_join_uses_delivered_baseline_when_refresh_fails() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_finalized_join_publication(&server).await;
    let db = server
        .database()
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory database");
    db.fail_get_room_by_id_for_test(true);

    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&fixture.room.id)
        .await;
    assert!(
        server
            .publish_finalized_join_membership(
                Arc::new(fixture.room.clone()),
                fixture.joiner,
                fixture.joined_player.clone(),
                guard,
            )
            .await,
        "transient refresh failure must not degrade a live finalized actor to lifecycle-only"
    );
    db.fail_get_room_by_id_for_test(false);

    assert!(matches!(
        recv(&mut fixture.joiner_rx).await.as_ref(),
        ServerMessage::SessionPlan(plan)
            if plan.topology == Topology::Mesh && plan.transport == Transport::WebRtc
    ));
    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::PlayerJoined { player } if player.id == fixture.joiner
    ));
    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::SessionPlan(plan)
            if plan.topology == Topology::Mesh && plan.transport == Transport::WebRtc
    ));
    assert!(server.connection_manager.has_client(&fixture.joiner));
    assert_silent(&mut fixture.joiner_rx).await;
    assert_silent(&mut fixture.incumbent_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn finalized_join_counts_its_mixed_membership_once_per_publication() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_finalized_join_publication(&server).await;
    let incumbent = fixture
        .room
        .players
        .keys()
        .copied()
        .find(|player_id| *player_id != fixture.joiner)
        .expect("fixture has one incumbent");
    // The incumbent drifts to relay-only after the sticky mesh+WebRTC plan was
    // stored: the publication proceeds over a mixed membership and must count
    // the incapable member exactly once (issue #421 observation seam).
    server.set_client_protocol(&incumbent, v3_relay_only());
    let observed_before = server
        .metrics
        .snapshot()
        .await
        .transport
        .mixed_path_members_observed;

    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&fixture.room.id)
        .await;
    assert!(
        server
            .publish_finalized_join_membership(
                Arc::new(fixture.room.clone()),
                fixture.joiner,
                fixture.joined_player.clone(),
                guard,
            )
            .await,
        "a drifted incumbent must not degrade the finalized join publication"
    );

    assert_eq!(
        server
            .metrics
            .snapshot()
            .await
            .transport
            .mixed_path_members_observed,
        observed_before + 1,
        "the finalized join publication counts its mixed membership exactly once"
    );
    assert!(matches!(
        recv(&mut fixture.joiner_rx).await.as_ref(),
        ServerMessage::SessionPlan(plan)
            if plan.topology == Topology::Mesh && plan.transport == Transport::WebRtc
    ));
    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::PlayerJoined { player } if player.id == fixture.joiner
    ));
    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::SessionPlan(plan)
            if plan.topology == Topology::Mesh && plan.transport == Transport::WebRtc
    ));
    assert_silent(&mut fixture.joiner_rx).await;
    assert_silent(&mut fixture.incumbent_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn finalized_join_counts_its_mixed_membership_once_across_routing_retries() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_finalized_join_publication(&server).await;
    let incumbent = fixture
        .room
        .players
        .keys()
        .copied()
        .find(|player_id| *player_id != fixture.joiner)
        .expect("fixture has one incumbent");
    server.set_client_protocol(&incumbent, v3_relay_only());
    let observed_before = server
        .metrics
        .snapshot()
        .await
        .transport
        .mixed_path_members_observed;
    // One routing change forces the publication through its retry loop; the
    // observation must stay anchored to the publication event, so the retried
    // attempt must not count the same mixed membership again.
    server
        .message_coordinator
        .fail_room_transactions_with_routing_changed_for_test(1);

    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&fixture.room.id)
        .await;
    assert!(
        server
            .publish_finalized_join_membership(
                Arc::new(fixture.room.clone()),
                fixture.joiner,
                fixture.joined_player.clone(),
                guard,
            )
            .await,
        "one routing change must be retried, not degrade the publication"
    );

    assert_eq!(
        server
            .metrics
            .snapshot()
            .await
            .transport
            .mixed_path_members_observed,
        observed_before + 1,
        "a retried publication counts its mixed membership exactly once, not once per attempt"
    );
    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::PlayerJoined { player } if player.id == fixture.joiner
    ));
    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::SessionPlan(_)
    ));
    assert!(
        matches!(
            recv(&mut fixture.joiner_rx).await.as_ref(),
            ServerMessage::SessionPlan(_)
        ),
        "the committed retry delivers the joiner's plan exactly once"
    );
    assert_silent(&mut fixture.joiner_rx).await;
    assert_silent(&mut fixture.incumbent_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn finalized_join_rejects_a_refresh_that_lost_the_joiner() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_finalized_join_publication(&server).await;
    let incumbent = fixture
        .room
        .players
        .keys()
        .copied()
        .find(|player_id| *player_id != fixture.joiner)
        .expect("fixture has one incumbent");
    assert!(server
        .database
        .remove_player_from_room(&fixture.room.id, &fixture.joiner)
        .await
        .expect("remove joiner from refreshed snapshot")
        .is_some());

    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&fixture.room.id)
        .await;
    assert!(
        server
            .publish_finalized_join_membership(
                Arc::new(fixture.room.clone()),
                fixture.joiner,
                fixture.joined_player.clone(),
                guard,
            )
            .await,
        "the delivered baseline remains authoritative when refresh loses the actor"
    );

    match recv(&mut fixture.joiner_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => {
            assert_eq!(plan.peers.len(), 1);
            assert_eq!(plan.peers[0].player_id, incumbent);
        }
        other => panic!("joiner expected its baseline SessionPlan, got {other:?}"),
    }
    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::PlayerJoined { player } if player.id == fixture.joiner
    ));
    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::SessionPlan(_)
    ));
    assert!(server.connection_manager.has_client(&fixture.joiner));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn finalized_join_uses_a_valid_newer_membership_refresh() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_finalized_join_publication(&server).await;
    let incumbent = fixture
        .room
        .players
        .keys()
        .copied()
        .find(|player_id| *player_id != fixture.joiner)
        .expect("fixture has one incumbent");
    assert!(server
        .database
        .remove_player_from_room(&fixture.room.id, &incumbent)
        .await
        .expect("remove stale incumbent")
        .is_some());
    server.connection_manager.clear_room_assignment(&incumbent);
    server
        .message_coordinator
        .unregister_local_client(&incumbent)
        .await
        .expect("unroute stale incumbent");

    let (replacement, mut replacement_rx) = register_client(&server).await;
    server.set_client_protocol(&replacement, v3_webrtc());
    assert!(server
        .database
        .add_player_to_room(&fixture.room.id, player_info(replacement, "replacement"),)
        .await
        .expect("add replacement incumbent"));
    server
        .connection_manager
        .assign_client_to_room(&replacement, fixture.room.id)
        .await;

    let database = server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .unwrap();
    let direct_reads = database.session_direct_projection_reads_for_test();
    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&fixture.room.id)
        .await;
    assert!(
        server
            .publish_finalized_join_membership(
                Arc::new(fixture.room.clone()),
                fixture.joiner,
                fixture.joined_player.clone(),
                guard,
            )
            .await
    );

    assert_eq!(
        database.session_direct_projection_reads_for_test(),
        direct_reads,
        "WebRTC join refresh must not copy Direct metadata"
    );
    match recv(&mut fixture.joiner_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => {
            assert_eq!(plan.peers.len(), 1);
            assert_eq!(plan.peers[0].player_id, replacement);
        }
        other => panic!("joiner expected refreshed SessionPlan, got {other:?}"),
    }
    assert!(matches!(
        recv(&mut replacement_rx).await.as_ref(),
        ServerMessage::PlayerJoined { player } if player.id == fixture.joiner
    ));
    match recv(&mut replacement_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => {
            assert_eq!(plan.peers.len(), 1);
            assert_eq!(plan.peers[0].player_id, fixture.joiner);
        }
        other => panic!("replacement expected refreshed SessionPlan, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn finalized_join_counts_every_committed_turn_plan_once() {
    let turn = TurnConfig {
        enabled: true,
        static_auth_secret: "super-secret".to_string(),
        urls: vec![TURN_URL.to_string()],
        stun_urls: vec![TURN_STUN_URL.to_string()],
        credential_ttl_secs: TURN_CREDENTIAL_TTL_SECS,
    };
    let server = create_test_server_with_session_and_turn(mesh_session_config(), turn).await;
    let mut fixture = setup_finalized_join_publication(&server).await;
    let late_before = server
        .metrics
        .session_plans_late_join
        .load(Ordering::Relaxed);
    let credentials_before = server
        .metrics
        .turn_credentials_issued
        .load(Ordering::Relaxed);

    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&fixture.room.id)
        .await;
    assert!(
        server
            .publish_finalized_join_membership(
                Arc::new(fixture.room.clone()),
                fixture.joiner,
                fixture.joined_player.clone(),
                guard,
            )
            .await
    );

    let actor_plan = recv(&mut fixture.joiner_rx).await;
    assert!(
        matches!(actor_plan.as_ref(), ServerMessage::SessionPlan(plan)
        if plan.ice_servers.iter().any(|server| server.username.is_some()))
    );
    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::PlayerJoined { .. }
    ));
    let incumbent_plan = recv(&mut fixture.incumbent_rx).await;
    assert!(
        matches!(incumbent_plan.as_ref(), ServerMessage::SessionPlan(plan)
        if plan.ice_servers.iter().any(|server| server.username.is_some()))
    );
    assert_eq!(
        server
            .metrics
            .session_plans_late_join
            .load(Ordering::Relaxed),
        late_before + 1
    );
    assert_eq!(
        server
            .metrics
            .turn_credentials_issued
            .load(Ordering::Relaxed),
        credentials_before + 2
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn finalized_v2_join_refreshes_v3_incumbents_without_counting_actor_plan() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_finalized_join_publication(&server).await;
    server.set_client_protocol(&fixture.joiner, NegotiatedProtocol::default());
    let late_before = server
        .metrics
        .session_plans_late_join
        .load(Ordering::Relaxed);

    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&fixture.room.id)
        .await;
    assert!(
        server
            .publish_finalized_join_membership(
                Arc::new(fixture.room.clone()),
                fixture.joiner,
                fixture.joined_player.clone(),
                guard,
            )
            .await
    );

    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::PlayerJoined { player } if player.id == fixture.joiner
    ));
    match recv(&mut fixture.incumbent_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => {
            assert_eq!(plan.topology, Topology::Mesh);
            assert!(
                plan.peers.is_empty(),
                "v2 actor is not a P2P pairing target"
            );
        }
        other => panic!("v3 incumbent expected authoritative refresh, got {other:?}"),
    }
    assert_silent(&mut fixture.joiner_rx).await;
    assert_eq!(
        server
            .metrics
            .session_plans_late_join
            .load(Ordering::Relaxed),
        late_before,
        "late-join metric counts an actor plan, not incumbent refresh frames"
    );
}

/// `turn_credentials_issued` is the total-issuance counter operators size TURN
/// capacity from, so it must move for every credential the server actually
/// hands out. A v2 joiner gets no plan of its own, but each v3 incumbent is
/// re-issued a fresh credential in its refreshed plan.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn finalized_join_counts_incumbent_credentials_without_an_actor_plan() {
    let turn = TurnConfig {
        enabled: true,
        static_auth_secret: "super-secret".to_string(),
        urls: vec![TURN_URL.to_string()],
        stun_urls: vec![TURN_STUN_URL.to_string()],
        credential_ttl_secs: TURN_CREDENTIAL_TTL_SECS,
    };
    let server = create_test_server_with_session_and_turn(mesh_session_config(), turn).await;
    let mut fixture = setup_finalized_join_publication(&server).await;
    server.set_client_protocol(&fixture.joiner, NegotiatedProtocol::default());
    let late_before = server
        .metrics
        .session_plans_late_join
        .load(Ordering::Relaxed);
    let credentials_before = server
        .metrics
        .turn_credentials_issued
        .load(Ordering::Relaxed);

    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&fixture.room.id)
        .await;
    assert!(
        server
            .publish_finalized_join_membership(
                Arc::new(fixture.room.clone()),
                fixture.joiner,
                fixture.joined_player.clone(),
                guard,
            )
            .await
    );

    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::PlayerJoined { player } if player.id == fixture.joiner
    ));
    match recv(&mut fixture.incumbent_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => assert!(
            plan.ice_servers
                .iter()
                .any(|server| server.username.is_some()),
            "the incumbent's refreshed plan carries a freshly minted credential"
        ),
        other => panic!("v3 incumbent expected authoritative refresh, got {other:?}"),
    }
    assert_eq!(
        server
            .metrics
            .session_plans_late_join
            .load(Ordering::Relaxed),
        late_before,
        "late-join metric counts an actor plan, not incumbent refresh frames"
    );
    assert_eq!(
        server
            .metrics
            .turn_credentials_issued
            .load(Ordering::Relaxed),
        credentials_before + 1,
        "every committed credential is counted, actor plan or not"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn finalized_join_transaction_failure_emits_terminal_boundary() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_finalized_join_publication(&server).await;
    let db = server
        .database()
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory database");
    db.fail_get_room_by_id_for_test(true);
    db.fail_remove_player_from_room_for_test(true);
    server
        .message_coordinator
        .fail_room_transactions_for_test(true);

    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&fixture.room.id)
        .await;
    assert!(
        server
            .publish_finalized_join_membership(
                Arc::new(fixture.room.clone()),
                fixture.joiner,
                fixture.joined_player.clone(),
                guard,
            )
            .await,
        "opening lifecycle fallback must commit before terminal teardown"
    );
    server
        .message_coordinator
        .fail_room_transactions_for_test(false);

    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::PlayerJoined { player } if player.id == fixture.joiner
    ));
    assert!(matches!(
        recv(&mut fixture.incumbent_rx).await.as_ref(),
        ServerMessage::PlayerLeft { player_id, epoch: Some(_), final_seq: Some(_) }
            if *player_id == fixture.joiner
    ));
    assert!(
        !server.connection_manager.has_client(&fixture.joiner),
        "explicit teardown must not depend on a real socket task"
    );
    assert_eq!(server.get_client_room(&fixture.joiner).await, None);
    assert!(db
        .get_room_players(&fixture.room.id)
        .await
        .expect("membership remains readable during removal outage")
        .iter()
        .any(|player| player.id == fixture.joiner));
    db.fail_get_room_by_id_for_test(false);
    db.fail_remove_player_from_room_for_test(false);
    assert_eq!(server.cleanup_pending_durable_player_detaches().await, 1);
    assert!(!db
        .get_room_players(&fixture.room.id)
        .await
        .expect("membership remains readable after recovery")
        .iter()
        .any(|player| player.id == fixture.joiner));
    let disconnected = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&fixture.joiner, &fixture.room.id, &fixture.reconnect_token)
        .await
        .expect("fail-closed teardown preserves the client-visible reconnect token");
    assert_eq!(disconnected.player_id, fixture.joiner);
    assert_eq!(disconnected.room_id, fixture.room.id);
    assert!(
        !disconnected.was_authority,
        "a failed non-authority join must not gain authority in its reconnect snapshot"
    );
    assert!(
        disconnected.player_info.is_some(),
        "pending cleanup/reconnect record retains the complete membership snapshot"
    );
    let terminated = fixture.joiner_rx.try_recv();
    assert!(matches!(
        terminated,
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn finalized_join_exhausts_a_zero_budget_routing_retry() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let fixture = setup_finalized_join_publication(&server).await;
    let mut zero_budget_baseline = fixture.room.clone();
    zero_budget_baseline.players.clear();

    // Keep one routed id out of the database snapshot so every exact-membership
    // commit reports RoutingChanged. The empty delivered baseline gives the
    // publication one attempt and exercises the saturating zero boundary.
    let (ghost, _ghost_rx) = register_client(&server).await;
    server.set_client_protocol(&ghost, v3_webrtc());
    server
        .connection_manager
        .assign_client_to_room(&ghost, fixture.room.id)
        .await;
    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&fixture.room.id)
        .await;

    let published = timeout(
        Duration::from_secs(1),
        server.publish_finalized_join_membership(
            Arc::new(zero_budget_baseline.clone()),
            fixture.joiner,
            fixture.joined_player,
            guard,
        ),
    )
    .await
    .expect("exhausted routing retries must terminate instead of spinning");
    assert!(published, "the lifecycle fallback still publishes");
    timeout(Duration::from_secs(1), async {
        while server.connection_manager.has_client(&fixture.joiner) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the failed actor is terminalized after retry exhaustion");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn missing_join_publication_snapshot_preserves_open_then_terminal_order() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let (incumbent, mut incumbent_rx) = register_client(&server).await;
    server.set_client_protocol(&incumbent, v3_webrtc());
    server
        .handle_join_room(
            &incumbent,
            "snapshot-order".to_string(),
            Some("SNP001".to_string()),
            "incumbent".to_string(),
            Some(2),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    let room_id = server
        .get_client_room(&incumbent)
        .await
        .expect("incumbent joined snapshot-order room");
    assert!(matches!(
        recv(&mut incumbent_rx).await.as_ref(),
        ServerMessage::RoomJoined(_)
    ));
    assert!(matches!(
        recv(&mut incumbent_rx).await.as_ref(),
        ServerMessage::LobbyStateChanged { .. }
    ));
    finalize_db_room(&server, &room_id, &[incumbent]).await;
    store_active_plan(&server, room_id, Topology::Mesh, Transport::WebRtc, None);

    let (joiner, mut joiner_rx) = register_client(&server).await;
    server.set_client_protocol(&joiner, v3_webrtc());
    server.fail_retain_room_publication_snapshot_for_test(true);
    server
        .handle_join_room(
            &joiner,
            "snapshot-order".to_string(),
            Some("SNP001".to_string()),
            "joiner".to_string(),
            Some(2),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    server.fail_retain_room_publication_snapshot_for_test(false);

    assert!(matches!(
        recv(&mut joiner_rx).await.as_ref(),
        ServerMessage::RoomJoined(payload)
            if payload.lobby_state == LobbyState::Finalized
    ));
    let opening_epoch = match recv(&mut incumbent_rx).await.as_ref() {
        ServerMessage::PlayerJoined { player } if player.id == joiner => {
            player.epoch.expect("opening lifecycle carries epoch")
        }
        other => panic!("incumbent expected PlayerJoined, got {other:?}"),
    };
    match recv(&mut incumbent_rx).await.as_ref() {
        ServerMessage::PlayerLeft {
            player_id,
            epoch: Some(epoch),
            final_seq: Some(_),
        } => {
            assert_eq!(*player_id, joiner);
            assert_eq!(*epoch, opening_epoch);
        }
        other => panic!("incumbent expected matching PlayerLeft, got {other:?}"),
    }
    assert!(!server.connection_manager.has_client(&joiner));
    let terminal_channel = timeout(Duration::from_secs(1), joiner_rx.recv())
        .await
        .expect("terminated join channel closes promptly");
    assert!(terminal_channel.is_none());
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn coordinator_pruned_join_actor_is_automatically_terminalized() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let FinalizedJoinPublicationFixture {
        joiner,
        room,
        joined_player,
        mut incumbent_rx,
        joiner_rx,
        ..
    } = setup_finalized_join_publication(&server).await;
    drop(joiner_rx);

    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&room.id)
        .await;
    assert!(
        server
            .publish_finalized_join_membership(Arc::new(room.clone()), joiner, joined_player, guard)
            .await
    );

    let opening_epoch = match recv(&mut incumbent_rx).await.as_ref() {
        ServerMessage::PlayerJoined { player } if player.id == joiner => {
            player.epoch.expect("opening lifecycle carries epoch")
        }
        other => panic!("incumbent expected PlayerJoined, got {other:?}"),
    };
    match recv(&mut incumbent_rx).await.as_ref() {
        ServerMessage::PlayerLeft {
            player_id,
            epoch: Some(epoch),
            final_seq: Some(_),
        } => {
            assert_eq!(*player_id, joiner);
            assert_eq!(*epoch, opening_epoch);
        }
        other => panic!("incumbent expected matching PlayerLeft, got {other:?}"),
    }
    assert!(!server.connection_manager.has_client(&joiner));
    assert_eq!(server.get_client_room(&joiner).await, None);
}

struct FinalizedReconnectFixture {
    existing: PlayerId,
    reconnecting: PlayerId,
    current: PlayerId,
    room_id: uuid::Uuid,
    token: String,
    existing_rx: mpsc::Receiver<Arc<ServerMessage>>,
    current_rx: mpsc::Receiver<Arc<ServerMessage>>,
}

async fn setup_mesh_reconnect(
    server: &Arc<EnhancedGameServer>,
    existing_capacity: usize,
    current_capacity: usize,
    finalized: bool,
) -> FinalizedReconnectFixture {
    setup_mesh_reconnect_with_ready(
        server,
        existing_capacity,
        current_capacity,
        finalized,
        false,
        2,
    )
    .await
}

async fn setup_mesh_reconnect_with_ready(
    server: &Arc<EnhancedGameServer>,
    existing_capacity: usize,
    current_capacity: usize,
    finalized: bool,
    ready: bool,
    max_players: u8,
) -> FinalizedReconnectFixture {
    let (existing, mut existing_rx) =
        register_client_with_queue_capacity(server, existing_capacity).await;
    let (reconnecting, mut old_rx) = register_client(server).await;
    let (current, current_rx) = register_client_with_queue_capacity(server, current_capacity).await;
    server.set_client_protocol(&existing, v3_webrtc());
    server.set_client_protocol(&reconnecting, v3_webrtc());
    server.set_client_protocol(&current, v3_webrtc());

    let room_id = create_db_room_with_max(server, existing, max_players).await;
    store_active_plan(server, room_id, Topology::Mesh, Transport::WebRtc, None);
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;
    if ready {
        server.handle_player_ready(&reconnecting).await;
        assert!(matches!(
            recv(&mut existing_rx).await.as_ref(),
            ServerMessage::LobbyStateChanged { .. }
        ));
        assert!(matches!(
            recv(&mut old_rx).await.as_ref(),
            ServerMessage::LobbyStateChanged { .. }
        ));
    }
    drop(old_rx);
    if finalized {
        finalize_db_room(server, &room_id, &[existing, reconnecting]).await;
    }

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(
            reconnecting,
            room_id,
            false,
            Some(reconnecting_info),
            server
                .connection_manager
                .game_data_epoch(&reconnecting)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await
        .expect("unroute disconnected player");

    FinalizedReconnectFixture {
        existing,
        reconnecting,
        current,
        room_id,
        token,
        existing_rx,
        current_rx,
    }
}

fn v3_webrtc() -> NegotiatedProtocol {
    NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::WebRtc],
        topologies: vec![Topology::Relay, Topology::Mesh],
    }
}

/// A v3 + WebRTC client that also advertises the `host` topology, so a
/// host-preferring room resolves to `host + webrtc` rather than downgrading.
fn v3_webrtc_host() -> NegotiatedProtocol {
    NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::WebRtc],
        topologies: vec![Topology::Relay, Topology::Host, Topology::Mesh],
    }
}

/// A v3 client advertising WebRTC *and* Direct transports plus the `host`
/// topology. It clears the late-join WebRTC gate (it supports WebRTC), so a room
/// that nonetheless resolves to `host + direct` (the deployment disabled WebRTC)
/// isolates the plan's *transport* gate rather than the per-peer capability gate.
fn v3_webrtc_direct_host() -> NegotiatedProtocol {
    NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::WebRtc, Transport::Direct],
        topologies: vec![Topology::Relay, Topology::Host],
    }
}

fn v3_relay_only() -> NegotiatedProtocol {
    NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay],
        topologies: vec![Topology::Relay],
    }
}

fn v2_with_webrtc_transport() -> NegotiatedProtocol {
    NegotiatedProtocol {
        version: 2,
        transports: vec![Transport::Relay, Transport::WebRtc],
        topologies: vec![Topology::Relay],
    }
}

/// Receive the next message or fail if none arrives promptly.
async fn recv(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) -> Arc<ServerMessage> {
    timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("channel still open")
        .expect("message present")
}

/// Assert that no message is pending within a short window.
async fn assert_silent(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) {
    match timeout(Duration::from_millis(100), receiver.recv()).await {
        Err(_) => {}
        Ok(Some(message)) => panic!("expected no message to be delivered, got {message:?}"),
        Ok(None) => panic!("channel closed while checking for silence"),
    }
}

async fn valid_signal_budget_used(server: &EnhancedGameServer, player_id: &PlayerId) -> u32 {
    server
        .rate_limiter
        .get_player_stats(player_id)
        .await
        .map_or(0, |stats| stats.signals)
}

fn error_code(message: &ServerMessage) -> Option<ErrorCode> {
    match message {
        ServerMessage::Error { error_code, .. } => error_code.clone(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Deterministic offerer selection.
// ---------------------------------------------------------------------------

#[test]
fn local_initiates_is_antisymmetric_and_irreflexive() {
    for _ in 0..256 {
        let a = PlayerId::new_v4();
        let b = PlayerId::new_v4();
        if a == b {
            continue;
        }
        // Exactly one side initiates.
        assert_ne!(local_initiates(a, b), local_initiates(b, a));
        // Lesser id initiates.
        if a < b {
            assert!(local_initiates(a, b));
            assert!(!local_initiates(b, a));
        } else {
            assert!(local_initiates(b, a));
            assert!(!local_initiates(a, b));
        }
        // Self never initiates.
        assert!(!local_initiates(a, a));
        assert!(!local_initiates(b, b));
    }
}

// ---------------------------------------------------------------------------
// handle_signal happy path + ordering.
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_delivered_to_same_room_peer_preserving_payload() {
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&bob, room_id)
        .await;

    // Drive a full offer -> answer -> ICE sequence and assert in-order delivery
    // with byte-identical payloads.
    let offer = json!({ "Offer": "v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\n" });
    let answer = json!({ "Answer": "v=0\r\no=- 3 4 IN IP4 0.0.0.0\r\n" });
    let ice = json!({ "IceCandidate": "candidate:1 1 UDP 2130706431 1.2.3.4 5000 typ host" });

    server.handle_signal(&alice, bob, offer.clone()).await;
    server.handle_signal(&bob, alice, answer.clone()).await;
    server.handle_signal(&alice, bob, ice.clone()).await;

    match recv(&mut bob_rx).await.as_ref() {
        ServerMessage::Signal { from, signal, .. } => {
            assert_eq!(*from, alice);
            assert_eq!(*signal, offer);
        }
        other => panic!("expected Signal(offer), got {other:?}"),
    }
    match recv(&mut alice_rx).await.as_ref() {
        ServerMessage::Signal { from, signal, .. } => {
            assert_eq!(*from, bob);
            assert_eq!(*signal, answer);
        }
        other => panic!("expected Signal(answer), got {other:?}"),
    }
    match recv(&mut bob_rx).await.as_ref() {
        ServerMessage::Signal { from, signal, .. } => {
            assert_eq!(*from, alice);
            assert_eq!(*signal, ice);
        }
        other => panic!("expected Signal(ice), got {other:?}"),
    }

    // The sender never receives its own signal echoed back.
    assert_silent(&mut alice_rx).await;
    assert_silent(&mut bob_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_inbound_signal_stops_waiting_for_activity_gate() {
    let server = create_test_server().await;
    let (alice, _alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    let lifecycle = server.client_lifecycle(&alice).unwrap();
    let activity_gate = lifecycle.lock().await;
    let mut dispatch = Box::pin(server.handle_client_message_from_lifecycle(
        &alice,
        ClientMessage::Signal {
            to: bob,
            generation: uuid::Uuid::nil(),
            signal: json!({"Offer": "waiting for activity admission"}),
        },
        Arc::clone(&lifecycle),
    ));
    assert!(futures_util::poll!(dispatch.as_mut()).is_pending());

    assert!(server
        .connection_manager
        .request_close_for(&alice, crate::coordination::CloseReason::Unregistered));
    timeout(Duration::from_millis(10), dispatch)
        .await
        .expect("closing signal must return while activity admission stays blocked");
    drop(activity_gate);
    let queued = bob_rx.try_recv();
    assert!(
        matches!(queued, Err(mpsc::error::TryRecvError::Empty)),
        "a canceled signal left a frame for the recipient: {queued:?}"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn inbound_signal_activity_write_respects_socket_close() {
    for closing in [false, true] {
        let server = create_test_server().await;
        let (alice, _alice_rx) = register_client(&server).await;
        let (bob, mut bob_rx) = register_client(&server).await;
        let room_id = create_db_room(&server, alice).await;
        for player in [alice, bob] {
            server.set_client_protocol(&player, v3_webrtc());
            server.assign_client_to_room(&player, room_id).await;
        }
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .unwrap();
        let storage = database.hold_room_writes_for_test().await;
        let lifecycle = server.client_lifecycle(&alice).unwrap();
        let payload = json!({"Offer": "waiting for room activity storage"});
        let generation = uuid::Uuid::from_u128(1);
        let mut dispatch = Box::pin(server.handle_client_message_from_lifecycle(
            &alice,
            ClientMessage::Signal {
                to: bob,
                generation,
                signal: payload.clone(),
            },
            Arc::clone(&lifecycle),
        ));
        assert!(futures_util::poll!(dispatch.as_mut()).is_pending());
        let mut teardown = Box::pin(lifecycle.lock());
        assert!(futures_util::poll!(teardown.as_mut()).is_pending());
        let queued = bob_rx.try_recv();
        assert!(
            matches!(queued, Err(mpsc::error::TryRecvError::Empty)),
            "a signal reached the recipient before the activity write: {queued:?}"
        );

        let bound = Duration::from_millis(10);
        if closing {
            assert!(server
                .connection_manager
                .request_close_for(&alice, crate::coordination::CloseReason::Unregistered));
            timeout(bound, dispatch)
                .await
                .expect("closing signal must return while the activity write stays blocked");
            let _guard = timeout(bound, teardown)
                .await
                .expect("teardown can take the lifecycle");
            drop(storage);
            let queued = bob_rx.try_recv();
            assert!(
                matches!(queued, Err(mpsc::error::TryRecvError::Empty)),
                "a canceled signal left a frame for the recipient: {queued:?}"
            );
        } else {
            drop(teardown);
            drop(storage);
            timeout(bound, dispatch)
                .await
                .expect("live signal finishes after storage unlocks");
            assert!(matches!(
                recv(&mut bob_rx).await.as_ref(),
                ServerMessage::Signal { from, generation: actual, signal }
                    if *from == alice && *actual == generation && *signal == payload
            ));
        }
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_from_a_replaced_connection_lifecycle_is_discarded() {
    let server = create_test_server().await;
    let (alice, _alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    let room_id = server
        .get_client_room(&alice)
        .await
        .expect("pair is room-routed");
    let old_lifecycle = server
        .connection_manager
        .client_lifecycle(&alice)
        .expect("sender has a lifecycle");
    let old_guard = old_lifecycle.lock().await;
    let lifecycle_refs_before_signal = Arc::strong_count(&old_lifecycle);
    let signal_task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server
                .handle_signal(&alice, bob, json!({ "Offer": "stale-lifecycle" }))
                .await;
        })
    };
    timeout(Duration::from_secs(1), async {
        while Arc::strong_count(&old_lifecycle) <= lifecycle_refs_before_signal {
            assert!(
                !signal_task.is_finished(),
                "signal handler exited before capturing the old lifecycle"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("signal handler must capture the old lifecycle before replacement");

    let (replacement_tx, mut replacement_rx) = mpsc::channel(16);
    server
        .connection_manager
        .connect_test_client(alice, replacement_tx, next_addr())
        .await;
    server.set_client_protocol(&alice, v3_webrtc());
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;
    drop(old_guard);
    signal_task.await.expect("stale signal task must not panic");

    assert_silent(&mut bob_rx).await;
    assert_silent(&mut replacement_rx).await;
    assert_eq!(
        server.metrics.signals_relayed.load(Ordering::Relaxed),
        0,
        "a stale signal must stop before dispatch"
    );
}

// ---------------------------------------------------------------------------
// Rejection branches.
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_from_player_not_in_room_is_rejected() {
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    // Neither is in a room.
    server
        .handle_signal(&alice, bob, json!({ "Offer": "x" }))
        .await;

    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::NotInRoom));
    assert_silent(&mut bob_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_to_unknown_target_is_rejected() {
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;

    // Target is a random, unregistered player id.
    server
        .handle_signal(&alice, PlayerId::new_v4(), json!({ "Offer": "x" }))
        .await;

    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalTargetNotFound));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_across_rooms_is_rejected() {
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    server
        .connection_manager
        .assign_client_to_room(&alice, uuid::Uuid::new_v4())
        .await;
    server
        .connection_manager
        .assign_client_to_room(&bob, uuid::Uuid::new_v4())
        .await;

    server
        .handle_signal(&alice, bob, json!({ "Offer": "x" }))
        .await;

    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::CrossRoomSignal));
    assert_silent(&mut bob_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_from_non_webrtc_sender_is_rejected() {
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    // v3 but relay-only -> no WebRTC transport negotiated.
    server.set_client_protocol(&alice, v3_relay_only());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&bob, room_id)
        .await;

    server
        .handle_signal(&alice, bob, json!({ "Offer": "x" }))
        .await;

    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::UnsupportedTransport));
    assert_silent(&mut bob_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_sender_must_be_v3_even_if_webrtc_transport_is_present() {
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v2_with_webrtc_transport());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&bob, room_id)
        .await;

    server
        .handle_signal(&alice, bob, json!({ "Offer": "x" }))
        .await;

    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::UnsupportedTransport));
    assert_silent(&mut bob_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_to_v2_peer_reports_target_not_found() {
    // Per-recipient v3 gating: a v3 sender targeting a v2 (relay-only) peer in the
    // same room must NOT deliver — it is reported as target-not-found.
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (legacy, mut legacy_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    // legacy uses the default v2 / relay-only protocol (no set_client_protocol).

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&legacy, room_id)
        .await;

    server
        .handle_signal(&alice, legacy, json!({ "Offer": "x" }))
        .await;

    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalTargetNotFound));
    assert_silent(&mut legacy_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_to_v3_relay_only_peer_reports_target_not_found() {
    // Negotiated WebRTC capability gating: the target must have negotiated BOTH
    // v3 AND the WebRTC transport. A v3 peer that advertised only `relay` (a
    // valid v3_relay_only state) must NOT be delivered a `Signal` it never
    // opted into; the sender is told the target was not found. This locks the
    // webrtc-transport gate that the v2-target test passes vacuously via the v3
    // check.
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (relay_only, mut relay_only_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&relay_only, v3_relay_only());

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&relay_only, room_id)
        .await;

    server
        .handle_signal(&alice, relay_only, json!({ "Offer": "x" }))
        .await;

    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalTargetNotFound));
    assert_silent(&mut relay_only_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn self_signal_is_rejected() {
    // A peer cannot WebRTC to itself: a self-targeted signal is rejected and the
    // sender never receives its own echoed `Signal`.
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;

    server
        .handle_signal(&alice, alice, json!({ "Offer": "x" }))
        .await;

    // The sender receives a rejection, not its own echoed signal.
    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalTargetNotFound));
    assert!(
        !matches!(msg.as_ref(), ServerMessage::Signal { .. }),
        "sender must not receive its own echoed Signal"
    );
    assert_silent(&mut alice_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_rate_limit_trips_after_budget() {
    let server = create_test_server_with_signals(2).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&bob, room_id)
        .await;

    // First two succeed and reach bob.
    server
        .handle_signal(&alice, bob, json!({ "IceCandidate": "1" }))
        .await;
    server
        .handle_signal(&alice, bob, json!({ "IceCandidate": "2" }))
        .await;
    assert!(matches!(
        recv(&mut bob_rx).await.as_ref(),
        ServerMessage::Signal { .. }
    ));
    assert!(matches!(
        recv(&mut bob_rx).await.as_ref(),
        ServerMessage::Signal { .. }
    ));

    // Third trips the limit: sender gets an error, bob receives nothing more.
    server
        .handle_signal(&alice, bob, json!({ "IceCandidate": "3" }))
        .await;
    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalRateLimited));
    assert_silent(&mut bob_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn rejected_signal_attempts_are_rate_limited() {
    let server = create_test_server_with_signal_limits(600, 1).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;

    server
        .handle_signal(&alice, PlayerId::new_v4(), json!({ "Offer": "bad-1" }))
        .await;
    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalTargetNotFound));

    server
        .handle_signal(&alice, PlayerId::new_v4(), json!({ "Offer": "bad-2" }))
        .await;
    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalRateLimited));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn rejected_signals_do_not_consume_valid_signal_budget() {
    let server = create_test_server_with_signal_limits(1, 4).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (legacy, mut legacy_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    // legacy stays default v2 / relay-only.
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    for player in [&alice, &legacy, &bob] {
        server
            .connection_manager
            .assign_client_to_room(player, room_id)
            .await;
    }

    server
        .handle_signal(&alice, legacy, json!({ "Offer": "bad-target" }))
        .await;
    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalTargetNotFound));
    assert_silent(&mut legacy_rx).await;

    server
        .handle_signal(&alice, bob, json!({ "IceCandidate": "valid" }))
        .await;
    assert!(matches!(
        recv(&mut bob_rx).await.as_ref(),
        ServerMessage::Signal { .. }
    ));

    server
        .handle_signal(&alice, bob, json!({ "IceCandidate": "over-budget" }))
        .await;
    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalRateLimited));
}

// ---------------------------------------------------------------------------
// Signal payload size cap (`security.max_signal_bytes`).
// ---------------------------------------------------------------------------

/// Register a v3+WebRTC pair sharing one room on `server`.
async fn webrtc_pair_in_room(
    server: &EnhancedGameServer,
) -> (
    PlayerId,
    mpsc::Receiver<Arc<ServerMessage>>,
    PlayerId,
    mpsc::Receiver<Arc<ServerMessage>>,
) {
    let (alice, alice_rx) = register_client(server).await;
    let (bob, bob_rx) = register_client(server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&bob, room_id)
        .await;

    (alice, alice_rx, bob, bob_rx)
}

/// #826: WebRTC dispatch waits for the lifecycle again after activity refresh.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn queued_webrtc_signal_stops_on_source_close_after_activity_refresh() {
    for close_source in [false, true] {
        let server = create_test_server_with_signals(1).await;
        let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
        let lifecycle = server.client_lifecycle(&alice).unwrap();
        let pause = super::message_router::arm_socket_dispatch_pause(alice);
        let generation = uuid::Uuid::new_v4();
        let signal = json!({"Offer": "queued after activity"});
        let mut dispatch = Box::pin(server.handle_client_message_from_lifecycle(
            &alice,
            ClientMessage::Signal {
                to: bob,
                generation,
                signal: signal.clone(),
            },
            Arc::clone(&lifecycle),
        ));
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .expect("the offer passed the router's activity refresh");

        let gate = lifecycle.lock().await;
        let attempts = lifecycle.lock_attempt_count_for_test();
        pause.release.notify_one();
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        timeout(
            Duration::from_secs(1),
            lifecycle.wait_for_lock_attempt_after_for_test(attempts),
        )
        .await
        .expect("the offer must queue for its source lifecycle");
        assert_eq!(valid_signal_budget_used(&server, &alice).await, 0);

        let bound = Duration::from_millis(10);
        if close_source {
            assert!(server
                .connection_manager
                .request_close_for(&alice, crate::coordination::CloseReason::ActivityTimeout,));
            timeout(bound, &mut dispatch)
                .await
                .expect("close must finish signal dispatch with the lifecycle gate held");
            drop(gate);
        } else {
            assert!(timeout(bound, &mut dispatch).await.is_err());
            drop(gate);
            timeout(bound, &mut dispatch)
                .await
                .expect("a live offer must finish after the gate opens");
            assert!(matches!(
                recv(&mut bob_rx).await.as_ref(),
                ServerMessage::Signal { from, generation: actual, signal: payload }
                if *from == alice && *actual == generation && *payload == signal
            ));
        }

        let expected_dispatches = u64::from(!close_source);
        assert_eq!(
            server.metrics.signals_relayed.load(Ordering::Relaxed),
            expected_dispatches
        );
        assert_eq!(
            valid_signal_budget_used(&server, &alice).await,
            u32::from(!close_source)
        );
        let source_tail = alice_rx.try_recv();
        assert!(
            matches!(source_tail, Err(mpsc::error::TryRecvError::Empty)),
            "unexpected reply to the source: {source_tail:?}"
        );
        let target_tail = bob_rx.try_recv();
        assert!(
            matches!(target_tail, Err(mpsc::error::TryRecvError::Empty)),
            "unexpected offer to the target: {target_tail:?}"
        );
    }
}

/// Serialized length of an opaque signal payload, exactly as the cap measures it.
fn payload_len(signal: &serde_json::Value) -> usize {
    serde_json::to_vec(signal).expect("signal serializes").len()
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_exactly_at_size_cap_is_relayed() {
    let payload = json!({ "Offer": "v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\n" });
    // Boundary: the cap equals the payload's canonical serialized length.
    let server = create_test_server_with_signal_policy(600, 60, payload_len(&payload)).await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;

    server.handle_signal(&alice, bob, payload.clone()).await;

    match recv(&mut bob_rx).await.as_ref() {
        ServerMessage::Signal { from, signal, .. } => {
            assert_eq!(*from, alice);
            assert_eq!(*signal, payload, "at-cap payload must relay byte-preserved");
        }
        other => panic!("expected Signal, got {other:?}"),
    }
    assert_silent(&mut alice_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_one_byte_over_size_cap_is_rejected() {
    let payload = json!({ "Offer": "v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\n" });
    // Boundary: cap is one byte below the payload's serialized length.
    let server = create_test_server_with_signal_policy(600, 60, payload_len(&payload) - 1).await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;

    server.handle_signal(&alice, bob, payload).await;

    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalTooLarge));
    if let ServerMessage::Error { message, .. } = msg.as_ref() {
        assert!(
            message.contains("bytes"),
            "rejection should name the sizes: {message}"
        );
    }
    assert_silent(&mut bob_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn oversized_signal_is_rejected_before_any_other_check() {
    // The size cap is step 0: even a sender that is not in any room gets the
    // size rejection, not NotInRoom, proving no relay work precedes the cap.
    let server = create_test_server_with_signal_policy(600, 60, 8).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());

    server
        .handle_signal(
            &alice,
            PlayerId::new_v4(),
            json!({ "Offer": "definitely-longer-than-eight-bytes" }),
        )
        .await;

    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalTooLarge));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn oversized_signal_rejection_does_not_consume_valid_signal_budget() {
    let small = json!({ "IceCandidate": "ok" });
    let oversized = json!({ "Offer": "x".repeat(64) });
    // Valid-signal budget of exactly 1, cap sized to admit only `small`.
    let server = create_test_server_with_signal_policy(1, 60, payload_len(&small)).await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;

    // Oversized first: rejected without touching the valid-signal budget.
    server.handle_signal(&alice, bob, oversized).await;
    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalTooLarge));
    assert_silent(&mut bob_rx).await;

    // The single valid-signal budget slot is still available...
    server.handle_signal(&alice, bob, small.clone()).await;
    match recv(&mut bob_rx).await.as_ref() {
        ServerMessage::Signal { signal, .. } => assert_eq!(*signal, small),
        other => panic!("expected Signal, got {other:?}"),
    }

    // ...and was budget slot #1 of 1, proving the oversized attempt did not
    // consume it.
    server.handle_signal(&alice, bob, small).await;
    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalRateLimited));
    assert_silent(&mut bob_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_dispatch_waits_for_room_plan_publication_gate() {
    let server = create_test_server().await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    let room_id = server
        .get_client_room(&alice)
        .await
        .expect("pair is room-routed");
    let publication_guard = server
        .message_coordinator
        .lock_room_event_mutation(&room_id)
        .await;
    let mut signal_task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server
                .handle_signal(&alice, bob, json!({ "Offer": "plan-gated" }))
                .await;
        })
    };

    assert!(
        timeout(Duration::from_millis(20), &mut signal_task)
            .await
            .is_err(),
        "signal must wait while a room plan publication owns the gate"
    );
    assert_silent(&mut bob_rx).await;
    drop(publication_guard);
    signal_task.await.expect("signal task must not panic");

    assert!(matches!(
        recv(&mut bob_rx).await.as_ref(),
        ServerMessage::Signal { from, signal, .. }
            if *from == alice && signal == &json!({ "Offer": "plan-gated" })
    ));
    assert_silent(&mut alice_rx).await;
}

/// #826: closing the sender must release its lifecycle before publication resumes.
async fn assert_close_cancels_room_gate_wait(transport_report: bool) {
    let server = create_test_server().await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    let room = server.get_client_room(&alice).await.unwrap();
    let lifecycle = server.connection_manager.client_lifecycle(&alice).unwrap();
    let close = server.connection_manager.close_signal_for(&alice).unwrap();
    let publication = server
        .message_coordinator
        .lock_room_event_mutation(&room)
        .await;
    let message = if transport_report {
        ClientMessage::TransportStatus {
            transport: Transport::WebRtc,
            connected: true,
        }
    } else {
        ClientMessage::Signal {
            to: bob,
            generation: uuid::Uuid::new_v4(),
            signal: json!({"Offer": "waiting for the room plan"}),
        }
    };
    let dispatch = server.handle_client_message(&alice, message);
    tokio::pin!(dispatch);
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    if transport_report {
        // Reports run in an owned task. Wait for the task to record the report
        // under the lifecycle lock before checking the publication wait.
        timeout(Duration::from_secs(1), async {
            while server.metrics.p2p_established.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("report task records the WebRTC connection before waiting");
    }
    let next_lifecycle_user = lifecycle.lock_owned();
    tokio::pin!(next_lifecycle_user);
    assert!(futures_util::poll!(&mut next_lifecycle_user).is_pending());

    assert!(close.request_close(crate::coordination::CloseReason::SlowConsumer));
    timeout(Duration::from_millis(10), dispatch)
        .await
        .expect("closed sender must finish before the room publication gate opens");
    assert!(futures_util::poll!(&mut next_lifecycle_user).is_ready());
    let alice_tail = alice_rx.try_recv();
    assert!(matches!(alice_tail, Err(mpsc::error::TryRecvError::Empty)));
    let bob_tail = bob_rx.try_recv();
    assert!(matches!(bob_tail, Err(mpsc::error::TryRecvError::Empty)));
    drop(publication);
}

#[tokio::test(start_paused = true)]
async fn offer_waiting_for_room_publication_stops_on_sender_close() {
    assert_close_cancels_room_gate_wait(false).await;
}

#[tokio::test(start_paused = true)]
async fn transport_report_waiting_for_room_publication_stops_on_sender_close() {
    assert_close_cancels_room_gate_wait(true).await;
}

/// #826: the routing read can wait even after the publication read succeeds.
async fn assert_close_cancels_routing_admission(transport_report: bool) {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        coordinator.clone(),
        Arc::new(InMemoryDistributedLock::new()),
        Arc::new(InMemoryDatabase::new()),
    )
    .await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    let room = server.get_client_room(&alice).await.unwrap();
    let lifecycle = server.connection_manager.client_lifecycle(&alice).unwrap();
    let close = server.connection_manager.close_signal_for(&alice).unwrap();
    let routing_writer = coordinator.room_routing_gates.write(room).await;
    let message = if transport_report {
        ClientMessage::TransportStatus {
            transport: Transport::WebRtc,
            connected: true,
        }
    } else {
        ClientMessage::Signal {
            to: bob,
            generation: uuid::Uuid::new_v4(),
            signal: json!({"Offer": "waiting for routing"}),
        }
    };

    let dispatch = server.handle_client_message(&alice, message);
    tokio::pin!(dispatch);
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    if transport_report {
        timeout(Duration::from_secs(1), async {
            while server.metrics.p2p_established.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the owned report task must start");
    }
    let publication = coordinator.lock_room_event_mutation(&room);
    tokio::pin!(publication);
    assert!(futures_util::poll!(&mut publication).is_pending());
    let teardown = lifecycle.lock_owned();
    tokio::pin!(teardown);
    assert!(futures_util::poll!(&mut teardown).is_pending());

    assert!(close.request_close(crate::coordination::CloseReason::SlowConsumer));
    timeout(Duration::from_millis(10), dispatch)
        .await
        .expect("closed sender must finish before the routing writer releases its lock");
    assert!(futures_util::poll!(&mut publication).is_ready());
    assert!(futures_util::poll!(&mut teardown).is_ready());
    let alice_tail = alice_rx.try_recv();
    assert!(matches!(alice_tail, Err(mpsc::error::TryRecvError::Empty)));
    let bob_tail = bob_rx.try_recv();
    assert!(matches!(bob_tail, Err(mpsc::error::TryRecvError::Empty)));
    drop(routing_writer);
}

#[tokio::test(start_paused = true)]
async fn offer_waiting_for_routing_admission_stops_on_sender_close() {
    assert_close_cancels_routing_admission(false).await;
}

#[tokio::test(start_paused = true)]
async fn transport_report_waiting_for_routing_admission_stops_on_sender_close() {
    assert_close_cancels_routing_admission(true).await;
}

/// #826: a pending metadata write must release the sender before admission resumes.
async fn assert_peer_metadata_admission_observes_close(block_routing: bool, close_source: bool) {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        coordinator.clone(),
        Arc::new(InMemoryDistributedLock::new()),
        Arc::new(InMemoryDatabase::new()),
    )
    .await;
    let (player, mut receiver, room) = register_refusal_source(&server).await;
    let lifecycle = server.connection_manager.client_lifecycle(&player).unwrap();
    let close = server.connection_manager.close_signal_for(&player).unwrap();
    let update = ConnectionInfo::Direct {
        host: "192.0.2.10".into(),
        port: 7777,
    };
    let (publication, routing) = if block_routing {
        (None, Some(coordinator.room_routing_gates.write(room).await))
    } else {
        (
            Some(coordinator.lock_room_event_mutation(&room).await),
            None,
        )
    };
    let dispatch = server.handle_client_message(
        &player,
        ClientMessage::ProvideConnectionInfo {
            connection_info: update.clone(),
        },
    );
    tokio::pin!(dispatch);
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    timeout(Duration::from_secs(1), async {
        loop {
            let lock = Arc::clone(&lifecycle).lock_owned();
            tokio::pin!(lock);
            if futures_util::poll!(&mut lock).is_pending() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the metadata update owns the lifecycle while waiting");

    if close_source {
        assert!(close.request_close(crate::coordination::CloseReason::SlowConsumer));
        timeout(Duration::from_millis(10), &mut dispatch)
            .await
            .expect("closing the sender must release pending metadata admission");
        let teardown = timeout(Duration::from_millis(10), lifecycle.lock_owned())
            .await
            .expect("teardown can take the lifecycle before admission resumes");
        drop(teardown);
        if block_routing {
            let next_publication = timeout(
                Duration::from_millis(10),
                coordinator.lock_room_event_mutation(&room),
            )
            .await
            .expect("canceled metadata admission must release the room gate");
            drop(next_publication);
        }
    } else {
        assert!(timeout(Duration::from_millis(10), &mut dispatch)
            .await
            .is_err());
    }
    let snapshot = server
        .database
        .get_room_by_id(&room)
        .await
        .unwrap()
        .unwrap();
    assert!(snapshot.players[&player].connection_info.is_none());
    drop(routing);
    drop(publication);

    if !close_source {
        timeout(Duration::from_secs(1), dispatch)
            .await
            .expect("a live metadata update must finish once admission opens");
        let snapshot = server
            .database
            .get_room_by_id(&room)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            snapshot.players[&player].connection_info,
            Some(Box::new(update))
        );
    }
    let tail = receiver.try_recv();
    assert!(matches!(
        tail,
        Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
    ));
}

#[tokio::test(start_paused = true)]
async fn peer_metadata_waiting_for_publication_stops_on_sender_close() {
    assert_peer_metadata_admission_observes_close(false, true).await;
}

#[tokio::test(start_paused = true)]
async fn peer_metadata_waiting_for_routing_stops_on_sender_close() {
    assert_peer_metadata_admission_observes_close(true, true).await;
}

#[tokio::test(start_paused = true)]
async fn live_peer_metadata_waits_for_publication_and_routing() {
    assert_peer_metadata_admission_observes_close(false, false).await;
    assert_peer_metadata_admission_observes_close(true, false).await;
}

/// #826: the socket can close between inbound activity and metadata admission.
#[tokio::test(start_paused = true)]
async fn peer_metadata_waiting_for_lifecycle_stops_on_sender_close() {
    let server = create_test_server().await;
    for close_source in [false, true] {
        let (player, _receiver, room) = register_refusal_source(&server).await;
        let lifecycle = server.client_lifecycle(&player).unwrap();
        let close = server.connection_manager.close_signal_for(&player).unwrap();
        let pause = super::message_router::arm_socket_dispatch_pause(player);
        let update = ConnectionInfo::Direct {
            host: "192.0.2.10".into(),
            port: 7777,
        };
        let dispatch = server.handle_client_message_from_lifecycle(
            &player,
            ClientMessage::ProvideConnectionInfo {
                connection_info: update.clone(),
            },
            Arc::clone(&lifecycle),
        );
        tokio::pin!(dispatch);
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .expect("the command must finish its activity check");
        let held = lifecycle.lock().await;
        pause.release.notify_one();
        assert!(timeout(Duration::from_millis(10), &mut dispatch)
            .await
            .is_err());

        if close_source {
            assert!(close.request_close(crate::coordination::CloseReason::ActivityTimeout));
            timeout(Duration::from_millis(10), &mut dispatch)
                .await
                .expect("queued metadata must finish before the lifecycle opens");
            drop(held);
        } else {
            drop(held);
            timeout(Duration::from_secs(1), dispatch)
                .await
                .expect("a live update must finish after admission opens");
        }
        let stored = server
            .database
            .get_room_by_id(&room)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.players[&player].connection_info,
            (!close_source).then_some(Box::new(update))
        );
        server.unregister_client(&player).await;
    }
}

/// #826: a refusal waiting to reach its socket must release teardown on close.
#[tokio::test(start_paused = true)]
async fn peer_metadata_refusal_waiting_for_routing_stops_on_sender_close() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            max_connection_info_bytes: 128,
            ..ServerConfig::default()
        },
        coordinator.clone(),
        Arc::new(InMemoryDistributedLock::new()),
        Arc::new(InMemoryDatabase::new()),
    )
    .await;
    let (closing, mut closing_rx, room) = register_refusal_source(&server).await;
    let (live, mut live_rx) = register_client(&server).await;
    let lifecycle = server.client_lifecycle(&closing).unwrap();
    let close = server
        .connection_manager
        .close_signal_for(&closing)
        .unwrap();
    let refusal = || ClientMessage::ProvideConnectionInfo {
        connection_info: ConnectionInfo::Custom {
            data: json!("a".repeat(256)),
        },
    };
    let routes = coordinator.local_clients.write().await;
    let closing_dispatch = server.handle_client_message(&closing, refusal());
    let live_dispatch = server.handle_client_message(&live, refusal());
    tokio::pin!(closing_dispatch, live_dispatch);
    assert!(timeout(Duration::from_millis(10), &mut closing_dispatch)
        .await
        .is_err());
    assert!(timeout(Duration::from_millis(10), &mut live_dispatch)
        .await
        .is_err());
    let teardown = lifecycle.lock_owned();
    tokio::pin!(teardown);
    assert!(futures_util::poll!(&mut teardown).is_pending());

    assert!(close.request_close(crate::coordination::CloseReason::ActivityTimeout));
    timeout(Duration::from_millis(10), closing_dispatch)
        .await
        .expect("closing metadata refusal must finish before the reply route opens");
    assert!(futures_util::poll!(&mut teardown).is_ready());
    assert!(futures_util::poll!(&mut live_dispatch).is_pending());
    drop(routes);

    live_dispatch.await;
    assert_eq!(
        error_code(recv(&mut live_rx).await.as_ref()),
        Some(ErrorCode::MessageTooLarge)
    );
    let closing_tail = closing_rx.try_recv();
    assert!(matches!(
        closing_tail,
        Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
    ));
    let stored = server
        .database
        .get_room_by_id(&room)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.players[&closing].connection_info.is_none());
}

/// #826: close can reach room teardown and preserve recovery during a blocked metadata reply.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_socket_close_releases_metadata_refusal_before_reconnect() {
    use crate::coordination::CloseReason;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

    type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
    const BOUND: Duration = Duration::from_secs(5);

    async fn send(socket: &mut Socket, message: ClientMessage) {
        timeout(
            BOUND,
            socket.send(Message::text(serde_json::to_string(&message).unwrap())),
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

    async fn connect(url: &str) -> Socket {
        let (mut socket, _) = timeout(BOUND, connect_async(url)).await.unwrap().unwrap();
        send(
            &mut socket,
            ClientMessage::Authenticate {
                app_id: "test-app".into(),
                connect_token: None,
                sdk_version: None,
                platform: None,
                game_data_format: None,
                protocol_version: Some(3),
                supported_transports: None,
                supported_topologies: None,
                requested_capabilities: None,
                game_data_codecs: None,
            },
        )
        .await;
        assert!(matches!(
            receive(&mut socket).await,
            ServerMessage::Authenticated { .. }
        ));
        assert!(
            matches!(receive(&mut socket).await, ServerMessage::ProtocolInfo(info)
            if info.protocol_version == Some(3))
        );
        socket
    }

    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            max_connection_info_bytes: 128,
            ..ServerConfig::default()
        },
        coordinator.clone(),
        Arc::new(InMemoryDistributedLock::new()),
        Arc::new(InMemoryDatabase::new()),
    )
    .await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let app = crate::websocket::create_router("*").with_state(Arc::clone(&server));
    let serve = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let mut socket = connect(&url).await;
    send(
        &mut socket,
        ClientMessage::JoinRoom {
            game_name: "metadata-close".into(),
            room_code: Some("META41".into()),
            player_name: "Source".into(),
            max_players: Some(2),
            supports_authority: Some(false),
            relay_transport: None,
            password: None,
            join_only: None,
        },
    )
    .await;
    let ServerMessage::RoomJoined(joined) = receive(&mut socket).await else {
        panic!("source must join before testing metadata");
    };
    let lifecycle = server.client_lifecycle(&joined.player_id).unwrap();
    let pause = super::message_router::arm_socket_dispatch_pause(joined.player_id);
    send(
        &mut socket,
        ClientMessage::ProvideConnectionInfo {
            connection_info: ConnectionInfo::Custom {
                data: json!("a".repeat(256)),
            },
        },
    )
    .await;
    timeout(BOUND, pause.reached.notified()).await.unwrap();
    let gate = coordinator.lock_room_event_mutation(&joined.room_id).await;
    let attempts = gate.mutation_attempt_count_for_test();
    let routes = coordinator.local_clients.write().await;
    pause.release.notify_one();
    timeout(BOUND, async {
        loop {
            let lock = Arc::clone(&lifecycle).lock_owned();
            tokio::pin!(lock);
            if futures_util::poll!(&mut lock).is_pending() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("metadata refusal must hold the lifecycle while it waits for routing");
    assert!(server
        .connection_manager
        .request_close_for(&joined.player_id, CloseReason::ActivityTimeout));
    let (arrival, close) = tokio::join!(
        timeout(
            BOUND,
            gate.wait_for_mutation_attempt_after_for_test(attempts)
        ),
        timeout(BOUND, async {
            while let Some(frame) = socket.next().await {
                if let Message::Close(Some(frame)) = frame.unwrap() {
                    return Some(u16::from(frame.code));
                }
            }
            None
        }),
    );
    drop(routes);
    drop(gate);
    assert_eq!(close.unwrap(), Some(4003));
    arrival.expect("teardown must reach the room gate before the reply route opens");
    timeout(BOUND, lifecycle.wait_for_unregister())
        .await
        .unwrap();

    let mut replacement = connect(&url).await;
    send(
        &mut replacement,
        ClientMessage::Reconnect {
            player_id: joined.player_id,
            room_id: joined.room_id,
            auth_token: joined.reconnection_token.unwrap(),
        },
    )
    .await;
    let ServerMessage::Reconnected(restored) = receive(&mut replacement).await else {
        panic!("replacement must receive its reconnect baseline");
    };
    assert_eq!(
        (restored.player_id, restored.room_id),
        (joined.player_id, joined.room_id)
    );
    let endpoint = ConnectionInfo::Direct {
        host: "192.0.2.10".into(),
        port: 7777,
    };
    send(
        &mut replacement,
        ClientMessage::ProvideConnectionInfo {
            connection_info: endpoint.clone(),
        },
    )
    .await;
    send(&mut replacement, ClientMessage::Ping).await;
    timeout(BOUND, async {
        loop {
            match receive(&mut replacement).await {
                ServerMessage::Pong => break,
                ServerMessage::Error { error_code, .. } => {
                    panic!("unexpected error on the replacement socket: {error_code:?}");
                }
                _ => {}
            }
        }
    })
    .await
    .expect("replacement must process the new endpoint and reply to its ping");
    let room = server
        .database
        .get_room_by_id(&joined.room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        room.players[&joined.player_id].connection_info,
        Some(Box::new(endpoint))
    );
    serve.abort();
    assert!(serve.await.unwrap_err().is_cancelled());
}

/// #826: close must cancel routing waits on both sides of capacity reservation.
async fn assert_close_cancels_delivery_routing(transport_report: bool) {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        coordinator.clone(),
        Arc::new(InMemoryDistributedLock::new()),
        Arc::new(InMemoryDatabase::new()),
    )
    .await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    let room = server.get_client_room(&alice).await.unwrap();
    let lifecycle = server.connection_manager.client_lifecycle(&alice).unwrap();
    let close = server.connection_manager.close_signal_for(&alice).unwrap();
    let metrics = &coordinator.metrics;
    let pause =
        transport_report.then(|| super::message_router::arm_transport_status_delivery_pause(alice));
    let message = if transport_report {
        ClientMessage::TransportStatus {
            transport: Transport::WebRtc,
            connected: true,
        }
    } else {
        for _ in 0..bob_rx.max_capacity() {
            assert!(coordinator
                .send_to_player_in_room(&bob, &room, Arc::new(ServerMessage::Pong))
                .await
                .unwrap());
        }
        ClientMessage::Signal {
            to: bob,
            generation: uuid::Uuid::new_v4(),
            signal: json!({"Offer": "waiting to commit"}),
        }
    };
    let canceled_before = metrics
        .websocket_deliveries_canceled
        .load(Ordering::Relaxed);
    let dispatch = server.handle_client_message(&alice, message);
    tokio::pin!(dispatch);
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    if let Some(pause) = &pause {
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .expect("the report must finish admission");
    } else {
        timeout(Duration::from_secs(1), async {
            while metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed)
                == 0
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the offer must wait for recipient capacity");
    }

    let routing_writer = coordinator.room_routing_gates.write(room).await;
    if let Some(pause) = &pause {
        super::message_router::disarm_transport_status_delivery_pause(&alice);
        pause.release.notify_one();
    } else {
        let freed_slot = bob_rx.try_recv().unwrap();
        assert!(matches!(freed_slot.as_ref(), ServerMessage::Pong));
        timeout(Duration::from_secs(1), async {
            while bob_rx.capacity() != 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the offer must own the available slot before routing resumes");
    }
    assert!(
        timeout(Duration::from_millis(1), &mut dispatch)
            .await
            .is_err(),
        "live delivery waits for the held routing writer"
    );

    assert!(close.request_close(crate::coordination::CloseReason::SlowConsumer));
    timeout(Duration::from_millis(10), dispatch)
        .await
        .expect("closed sender must finish before delivery routing resumes");
    let publication = coordinator.lock_room_event_mutation(&room);
    tokio::pin!(publication);
    assert!(futures_util::poll!(&mut publication).is_ready());
    let teardown = lifecycle.lock_owned();
    tokio::pin!(teardown);
    assert!(futures_util::poll!(&mut teardown).is_ready());
    if !transport_report {
        assert_eq!(
            bob_rx.capacity(),
            1,
            "cancel must release the reserved slot"
        );
        for _ in 1..bob_rx.max_capacity() {
            let queued = bob_rx.try_recv().unwrap();
            assert!(matches!(queued.as_ref(), ServerMessage::Pong));
        }
    }
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        canceled_before + u64::from(!transport_report),
        "record a canceled delivery only when there was an attempt"
    );
    let alice_tail = alice_rx.try_recv();
    assert!(matches!(alice_tail, Err(mpsc::error::TryRecvError::Empty)));
    let bob_tail = bob_rx.try_recv();
    assert!(matches!(bob_tail, Err(mpsc::error::TryRecvError::Empty)));
    drop(routing_writer);
}

#[tokio::test(start_paused = true)]
async fn transport_report_waiting_for_delivery_routing_stops_on_sender_close() {
    assert_close_cancels_delivery_routing(true).await;
}

#[tokio::test(start_paused = true)]
async fn reserved_offer_waiting_for_delivery_routing_stops_on_sender_close() {
    assert_close_cancels_delivery_routing(false).await;
}

/// A recipient timeout commits its close before route pruning can wait.
async fn assert_sender_close_releases_recipient_cleanup(transport_report: bool) {
    use crate::coordination::CloseReason;

    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        coordinator.clone(),
        Arc::new(InMemoryDistributedLock::new()),
        Arc::new(InMemoryDatabase::new()),
    )
    .await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    let room = server.get_client_room(&alice).await.unwrap();
    let lifecycle = server.connection_manager.client_lifecycle(&alice).unwrap();
    let alice_close = server.connection_manager.close_signal_for(&alice).unwrap();
    let bob_close = server.connection_manager.close_signal_for(&bob).unwrap();
    for _ in 0..bob_rx.max_capacity() {
        assert!(coordinator
            .send_to_player_in_room(&bob, &room, Arc::new(ServerMessage::Pong))
            .await
            .unwrap());
    }
    let message = if transport_report {
        ClientMessage::TransportStatus {
            transport: Transport::WebRtc,
            connected: true,
        }
    } else {
        ClientMessage::Signal {
            to: bob,
            generation: uuid::Uuid::new_v4(),
            signal: json!({"Offer": "recipient timeout"}),
        }
    };
    let dispatch = server.handle_client_message(&alice, message);
    tokio::pin!(dispatch);
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    timeout(Duration::from_secs(1), async {
        while coordinator
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("delivery must wait for recipient capacity");

    let routing_writer = coordinator.room_routing_gates.write(room).await;
    let mut recipient_close = bob_close.subscribe();
    assert_eq!(
        timeout(
            coordinator.slow_consumer_timeout + Duration::from_secs(1),
            recipient_close.closed()
        )
        .await
        .expect("full recipient queue must time out"),
        Some(CloseReason::SlowConsumer)
    );
    assert!(coordinator.local_clients.read().await.contains_key(&bob));
    assert!(futures_util::poll!(&mut dispatch).is_pending());

    assert!(alice_close.request_close(CloseReason::Unregistered));
    timeout(Duration::from_millis(10), dispatch)
        .await
        .expect("sender must finish before recipient route pruning can resume");
    let publication = coordinator.lock_room_event_mutation(&room);
    tokio::pin!(publication);
    assert!(futures_util::poll!(&mut publication).is_ready());
    let teardown = lifecycle.lock_owned();
    tokio::pin!(teardown);
    assert!(futures_util::poll!(&mut teardown).is_ready());
    let alice_tail = alice_rx.try_recv();
    assert!(matches!(alice_tail, Err(mpsc::error::TryRecvError::Empty)));

    drop(routing_writer);
    timeout(Duration::from_secs(1), async {
        while coordinator.local_clients.read().await.contains_key(&bob) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the timed-out physical route must still be pruned");
    for _ in 0..bob_rx.max_capacity() {
        let queued = bob_rx.try_recv().unwrap();
        assert!(matches!(queued.as_ref(), ServerMessage::Pong));
    }
    assert_eq!(
        coordinator
            .metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        coordinator
            .metrics
            .websocket_messages_dropped
            .load(Ordering::Relaxed),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn offer_recipient_cleanup_releases_closing_sender() {
    assert_sender_close_releases_recipient_cleanup(false).await;
}

#[tokio::test(start_paused = true)]
async fn transport_report_recipient_cleanup_releases_closing_sender() {
    assert_sender_close_releases_recipient_cleanup(true).await;
}

/// #826: a pending refusal must release the source lifecycle on close.
#[tokio::test(start_paused = true)]
async fn signal_refusal_waiting_for_reply_budget_stops_on_sender_close() {
    let server = create_test_server_with_signal_limits(600, 1).await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    let lifecycle = server.connection_manager.client_lifecycle(&alice).unwrap();
    let close = server.connection_manager.close_signal_for(&alice).unwrap();
    let refusal = |player| ClientMessage::Signal {
        to: player,
        generation: uuid::Uuid::new_v4(),
        signal: json!({"Offer": "self signal"}),
    };

    let entries = server.rate_limiter.hold_player_entries_for_test().await;
    let dispatch = server.handle_client_message(&alice, refusal(alice));
    tokio::pin!(dispatch);
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    let teardown = lifecycle.lock_owned();
    tokio::pin!(teardown);
    assert!(futures_util::poll!(&mut teardown).is_pending());

    // The same pending refusal waits for the budget while its source is live.
    let live_dispatch = server.handle_client_message(&bob, refusal(bob));
    tokio::pin!(live_dispatch);
    assert!(futures_util::poll!(&mut live_dispatch).is_pending());

    assert!(close.request_close(crate::coordination::CloseReason::SlowConsumer));
    timeout(Duration::from_millis(10), &mut dispatch)
        .await
        .expect("closed sender must finish before the refusal budget unlocks");
    assert!(futures_util::poll!(&mut teardown).is_ready());
    assert!(futures_util::poll!(&mut live_dispatch).is_pending());
    drop(entries);

    live_dispatch.await;
    assert_eq!(
        error_code(recv(&mut bob_rx).await.as_ref()),
        Some(ErrorCode::SignalTargetNotFound)
    );
    server.handle_client_message(&bob, refusal(bob)).await;
    assert_eq!(
        error_code(recv(&mut bob_rx).await.as_ref()),
        Some(ErrorCode::SignalRateLimited)
    );
    assert!(server.rate_limiter.check_signal_error(&alice).await.is_ok());
    let alice_tail = alice_rx.try_recv();
    assert!(matches!(alice_tail, Err(mpsc::error::TryRecvError::Empty)));
}

#[tokio::test(start_paused = true)]
async fn signal_refusal_waiting_for_reply_routing_stops_on_sender_close() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        coordinator.clone(),
        Arc::new(InMemoryDistributedLock::new()),
        Arc::new(InMemoryDatabase::new()),
    )
    .await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    let lifecycle = server.connection_manager.client_lifecycle(&alice).unwrap();
    let close = server.connection_manager.close_signal_for(&alice).unwrap();
    let refusal = |player| ClientMessage::Signal {
        to: player,
        generation: uuid::Uuid::new_v4(),
        signal: json!({"Offer": "self signal"}),
    };

    // Neither the refusal limiter nor the outbound queues are contended.
    let routes = coordinator.local_clients.write().await;
    let closing_dispatch = server.handle_client_message(&alice, refusal(alice));
    let live_dispatch = server.handle_client_message(&bob, refusal(bob));
    tokio::pin!(closing_dispatch, live_dispatch);
    assert!(timeout(Duration::from_millis(1), &mut closing_dispatch)
        .await
        .is_err());
    assert!(timeout(Duration::from_millis(1), &mut live_dispatch)
        .await
        .is_err());
    let teardown = lifecycle.lock_owned();
    tokio::pin!(teardown);
    assert!(futures_util::poll!(&mut teardown).is_pending());

    assert!(close.request_close(crate::coordination::CloseReason::ActivityTimeout));
    timeout(Duration::from_millis(10), &mut closing_dispatch)
        .await
        .expect("closed sender must finish before the reply route unlocks");
    assert!(futures_util::poll!(&mut teardown).is_ready());
    assert!(futures_util::poll!(&mut live_dispatch).is_pending());
    drop(routes);

    live_dispatch.await;
    assert_eq!(
        error_code(recv(&mut bob_rx).await.as_ref()),
        Some(ErrorCode::SignalTargetNotFound)
    );
    let alice_tail = alice_rx.try_recv();
    assert!(matches!(alice_tail, Err(mpsc::error::TryRecvError::Empty)));
    let bob_tail = bob_rx.try_recv();
    assert!(matches!(bob_tail, Err(mpsc::error::TryRecvError::Empty)));
}

/// #826: a refused signal reply must release its source when close wins the reply wait.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_releases_a_refused_signal_reply_wait() {
    let server = create_test_server_with_signals(60).await;
    let (alice, mut alice_rx, _bob, _bob_rx) = webrtc_pair_in_room(&server).await;
    let lifecycle = server.client_lifecycle(&alice).unwrap();
    drop(lifecycle.lock().await);
    let capacity = alice_rx.max_capacity();
    for _ in 0..capacity {
        server
            .message_coordinator
            .send_to_player(&alice, Arc::new(ServerMessage::Pong))
            .await
            .expect("fill reply queue");
    }
    let backpressure = &server.metrics.websocket_backpressure_events;
    let before = backpressure.load(Ordering::Acquire);
    let dropped = &server.metrics.websocket_messages_dropped;
    let dropped_before = dropped.load(Ordering::Acquire);
    let refusal = ClientMessage::Signal {
        to: alice,
        generation: uuid::Uuid::new_v4(),
        signal: json!({"Offer": "self signal"}),
    };
    let mut dispatch = Box::pin(server.handle_client_message(&alice, refusal));
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    timeout(Duration::from_secs(1), async {
        while backpressure.load(Ordering::Acquire) == before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("signal refusal must reach the full reply queue");
    assert!(server
        .connection_manager
        .request_close_for(&alice, crate::coordination::CloseReason::ActivityTimeout));
    timeout(Duration::from_millis(10), &mut dispatch)
        .await
        .expect("close releases dispatch while the queue is full");
    let _guard = timeout(Duration::from_millis(10), lifecycle.lock())
        .await
        .expect("close releases lifecycle while the queue is full");
    let mut queued = Vec::new();
    loop {
        match alice_rx.try_recv() {
            Ok(message) => queued.push(message),
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("source queue closed while draining earlier frames")
            }
        }
    }
    assert_eq!(
        queued.len(),
        capacity,
        "source keeps only its earlier queued frames"
    );
    assert!(
        queued
            .iter()
            .all(|message| matches!(message.as_ref(), ServerMessage::Pong)),
        "a closed source must receive no stale signal refusal"
    );
    timeout(Duration::from_secs(1), async {
        while dropped.load(Ordering::Acquire) == dropped_before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("refused signal delivery finishes after close");
    let late = alice_rx.try_recv();
    assert!(
        matches!(late, Err(mpsc::error::TryRecvError::Empty)),
        "no signal refusal arrives after capacity frees: {late:?}"
    );
}

/// #826: a failed signal delivery reply must release its source on close.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_releases_a_failed_signal_delivery_reply_wait() {
    let server = create_test_server_with_signals(60).await;
    let (alice, mut alice_rx, bob, bob_rx) = webrtc_pair_in_room(&server).await;
    let lifecycle = server.client_lifecycle(&alice).unwrap();
    drop(lifecycle.lock().await);
    let room = server.get_client_room(&alice).await.unwrap();
    let coordinator = server.message_coordinator.as_ref();
    let alice_capacity = alice_rx.max_capacity();
    for (player, capacity) in [(alice, alice_capacity), (bob, bob_rx.max_capacity())] {
        for _ in 0..capacity {
            coordinator
                .send_to_player_in_room(&player, &room, Arc::new(ServerMessage::Pong))
                .await
                .unwrap();
        }
    }
    let backpressure = &server.metrics.websocket_backpressure_events;
    let before = backpressure.load(Ordering::Acquire);
    let dropped = &server.metrics.websocket_messages_dropped;
    let dropped_before = dropped.load(Ordering::Acquire);
    let mut dispatch = Box::pin(server.handle_client_message(
        &alice,
        ClientMessage::Signal {
            to: bob,
            generation: uuid::Uuid::new_v4(),
            signal: json!({"Offer": "target timeout"}),
        },
    ));
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    timeout(Duration::from_secs(1), async {
        while backpressure.load(Ordering::Acquire) == before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("signal must wait for target capacity");
    tokio::time::advance(Duration::from_secs(6)).await;
    timeout(Duration::from_secs(1), async {
        while backpressure.load(Ordering::Acquire) < before + 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("failed signal delivery must wait for source reply capacity");
    assert!(server
        .connection_manager
        .request_close_for(&alice, crate::coordination::CloseReason::ActivityTimeout));
    timeout(Duration::from_millis(10), &mut dispatch)
        .await
        .expect("close releases dispatch while the failed delivery reply waits");
    let _guard = timeout(Duration::from_millis(10), lifecycle.lock())
        .await
        .expect("close releases lifecycle while the failed delivery reply waits");
    let mut queued = Vec::new();
    loop {
        match alice_rx.try_recv() {
            Ok(message) => queued.push(message),
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("source queue closed while draining earlier frames")
            }
        }
    }
    assert_eq!(
        queued.len(),
        alice_capacity,
        "source keeps only its earlier queued frames"
    );
    assert!(
        queued
            .iter()
            .all(|message| matches!(message.as_ref(), ServerMessage::Pong)),
        "a closed source must receive no stale failed-delivery refusal"
    );
    timeout(Duration::from_secs(1), async {
        while dropped.load(Ordering::Acquire) == dropped_before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("failed delivery refusal finishes after close");
    let late = alice_rx.try_recv();
    assert!(
        matches!(late, Err(mpsc::error::TryRecvError::Empty)),
        "no failed-delivery refusal arrives after capacity frees: {late:?}"
    );
}

/// #2313: a refused reconnect reply must release its source when close wins the reply wait.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_releases_a_refused_reconnect_reply_wait() {
    let server = create_test_server().await;
    let (source, mut replies) = register_client_with_queue_capacity(&server, 8).await;
    let lifecycle = server.client_lifecycle(&source).unwrap();
    drop(lifecycle.lock().await);
    let capacity = replies.max_capacity();
    for _ in 0..capacity {
        server
            .message_coordinator
            .send_to_player(&source, Arc::new(ServerMessage::Pong))
            .await
            .expect("fill reply queue");
    }
    let drain = server.begin_shutdown_drain();
    assert!(drain.started_by_this_call);
    let backpressure = &server.metrics.websocket_backpressure_events;
    let before = backpressure.load(Ordering::Acquire);
    let dropped = &server.metrics.websocket_messages_dropped;
    let dropped_before = dropped.load(Ordering::Acquire);
    let reconnect_player = PlayerId::new_v4();
    let room_id = crate::protocol::RoomId::new_v4();
    let mut dispatch = Box::pin(
        server.handle_reconnect_with_identity_operation_from_lifecycle(
            &source,
            &reconnect_player,
            &room_id,
            "unused",
            None,
            None,
            Arc::clone(&lifecycle),
        ),
    );
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    timeout(Duration::from_secs(1), async {
        while backpressure.load(Ordering::Acquire) == before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("reconnect refusal must reach the full reply queue");
    assert!(server
        .connection_manager
        .request_close_for(&source, crate::coordination::CloseReason::ActivityTimeout));
    assert!(!timeout(Duration::from_millis(10), &mut dispatch)
        .await
        .expect("close releases dispatch while the queue is full"));
    let _guard = timeout(Duration::from_millis(10), lifecycle.lock())
        .await
        .expect("close releases lifecycle while the queue is full");
    let mut queued = Vec::new();
    loop {
        match replies.try_recv() {
            Ok(message) => queued.push(message),
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("source queue closed while draining earlier frames")
            }
        }
    }
    assert_eq!(
        queued.len(),
        capacity,
        "source keeps only its earlier queued frames"
    );
    assert!(
        queued
            .iter()
            .all(|message| matches!(message.as_ref(), ServerMessage::Pong)),
        "a closed source must receive no stale reconnect refusal"
    );
    timeout(Duration::from_secs(1), async {
        while dropped.load(Ordering::Acquire) == dropped_before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("refused reconnect delivery finishes after close");
    let late = replies.try_recv();
    assert!(
        matches!(late, Err(mpsc::error::TryRecvError::Empty)),
        "no reconnect refusal arrives after capacity frees: {late:?}"
    );
}

/// #2313: an open source still receives its reconnect refusal after capacity frees.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn open_socket_receives_a_refused_reconnect_reply_after_capacity_frees() {
    let server = create_test_server().await;
    let (source, mut replies) = register_client_with_queue_capacity(&server, 8).await;
    let lifecycle = server.client_lifecycle(&source).unwrap();
    drop(lifecycle.lock().await);
    let capacity = replies.max_capacity();
    for _ in 0..capacity {
        server
            .message_coordinator
            .send_to_player(&source, Arc::new(ServerMessage::Pong))
            .await
            .expect("fill reply queue");
    }
    let drain = server.begin_shutdown_drain();
    assert!(drain.started_by_this_call);
    let backpressure = &server.metrics.websocket_backpressure_events;
    let before = backpressure.load(Ordering::Acquire);
    let reconnect_player = PlayerId::new_v4();
    let room_id = crate::protocol::RoomId::new_v4();
    let mut dispatch = Box::pin(
        server.handle_reconnect_with_identity_operation_from_lifecycle(
            &source,
            &reconnect_player,
            &room_id,
            "unused",
            None,
            None,
            Arc::clone(&lifecycle),
        ),
    );
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    timeout(Duration::from_secs(1), async {
        while backpressure.load(Ordering::Acquire) == before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("reconnect refusal must reach the full reply queue");
    let first = replies.try_recv().expect("queued frame");
    assert!(matches!(first.as_ref(), ServerMessage::Pong));
    assert!(!timeout(Duration::from_secs(1), &mut dispatch)
        .await
        .expect("open source refusal completes after capacity frees"));
    let mut queued = Vec::new();
    loop {
        match replies.try_recv() {
            Ok(message) => queued.push(message),
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("source queue closed while draining queued frames")
            }
        }
    }
    assert_eq!(
        queued.len(),
        capacity,
        "open source receives its queued frames and one refusal"
    );
    assert!(queued[..capacity - 1]
        .iter()
        .all(|message| matches!(message.as_ref(), ServerMessage::Pong)));
    match queued.last().map(|message| message.as_ref()) {
        Some(ServerMessage::ReconnectionFailed { error_code, .. }) => {
            assert_eq!(*error_code, ErrorCode::ServerDraining);
        }
        other => panic!("expected one reconnect refusal, got {other:?}"),
    }
    let _guard = timeout(Duration::from_millis(10), lifecycle.lock())
        .await
        .expect("open source lifecycle released after dispatch");
}

/// #826: the advisory may be skipped, but the close must proceed.
#[tokio::test(start_paused = true)]
async fn signal_error_reply_exhaustion_closes_without_waiting_for_advisory_route() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let config = ServerConfig {
        rate_limit_config: RateLimitConfig {
            max_inbound_error_replies: 1,
            ..RateLimitConfig::default()
        },
        ..ServerConfig::default()
    };
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        config,
        coordinator.clone(),
        Arc::new(InMemoryDistributedLock::new()),
        Arc::new(InMemoryDatabase::new()),
    )
    .await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    let refusal = |player| ClientMessage::Signal {
        to: player,
        generation: uuid::Uuid::new_v4(),
        signal: json!({"Offer": "self signal"}),
    };

    for (player, rx) in [(alice, &mut alice_rx), (bob, &mut bob_rx)] {
        server.handle_client_message(&player, refusal(player)).await;
        assert_eq!(
            error_code(recv(rx).await.as_ref()),
            Some(ErrorCode::SignalTargetNotFound)
        );
    }

    let bob_close = server.connection_manager.close_signal_for(&bob).unwrap();
    server.handle_client_message(&bob, refusal(bob)).await;
    assert_eq!(
        error_code(recv(&mut bob_rx).await.as_ref()),
        Some(ErrorCode::RateLimitExceeded),
        "an available route carries the advisory"
    );
    assert_eq!(
        bob_close.requested_reason(),
        Some(crate::coordination::CloseReason::InboundRateLimited)
    );

    let alice_close = server.connection_manager.close_signal_for(&alice).unwrap();
    let lifecycle = server.connection_manager.client_lifecycle(&alice).unwrap();
    let routes = coordinator.local_clients.write().await;
    timeout(
        Duration::from_millis(10),
        server.handle_client_message(&alice, refusal(alice)),
    )
    .await
    .expect("the exhausting signal must finish while the advisory route is locked");
    assert_eq!(
        alice_close.requested_reason(),
        Some(crate::coordination::CloseReason::InboundRateLimited)
    );
    let teardown = lifecycle.lock_owned();
    tokio::pin!(teardown);
    assert!(futures_util::poll!(&mut teardown).is_ready());
    let alice_tail = alice_rx.try_recv();
    assert!(matches!(alice_tail, Err(mpsc::error::TryRecvError::Empty)));
    drop(routes);
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn canceled_signal_caller_preserves_admitted_offer() {
    let server = create_test_server().await;
    let (alice, _alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client_with_queue_capacity(&server, 1).await;
    for player in [alice, bob] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    let room_id = create_db_room(&server, alice).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(bob, "Bob"))
        .await
        .unwrap();
    for player in [alice, bob] {
        server
            .connection_manager
            .assign_client_to_room(&player, room_id)
            .await;
    }
    server
        .message_coordinator
        .send_to_player(&bob, Arc::new(ServerMessage::Pong))
        .await
        .unwrap();
    let sending_server = Arc::clone(&server);
    let generation = uuid::Uuid::new_v4();
    let offer = json!({"Offer": "accepted-offer"});
    let expected = offer.clone();
    let caller = tokio::spawn(async move {
        sending_server
            .handle_signal_in_generation(&alice, bob, generation, offer)
            .await;
    });
    timeout(Duration::from_secs(1), async {
        while server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("offer reaches actual target backpressure");
    assert_eq!(server.metrics.signals_relayed.load(Ordering::Relaxed), 1);
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    let lifecycle = server.connection_manager.client_lifecycle(&alice).unwrap();
    let attempts = lifecycle.lock_attempt_count_for_test();
    let next_server = server.clone();
    let next = tokio::spawn(async move {
        next_server
            .handle_signal_in_generation(&alice, bob, generation, json!({"candidate": "next"}))
            .await;
    });
    timeout(
        Duration::from_secs(1),
        lifecycle.wait_for_lock_attempt_after_for_test(attempts),
    )
    .await
    .expect("next signal reaches its source lifecycle");
    assert!(
        !next.is_finished(),
        "a later source signal cannot overtake its held offer"
    );
    assert!(matches!(
        recv(&mut bob_rx).await.as_ref(),
        ServerMessage::Pong
    ));
    assert!(matches!(recv(&mut bob_rx).await.as_ref(),
        ServerMessage::Signal { from, generation: actual_generation, signal }
        if *from == alice && *actual_generation == generation && *signal == expected));
    next.await.unwrap();
    assert!(matches!(recv(&mut bob_rx).await.as_ref(),
        ServerMessage::Signal { signal, .. } if *signal == json!({"candidate": "next"})));
    let bob_rx_tail = bob_rx.try_recv();
    assert!(matches!(bob_rx_tail, Err(mpsc::error::TryRecvError::Empty)));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn backpressured_signal_finishes_before_target_leave_and_rejoin() {
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    for player in [alice, bob] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    let room_id = create_db_room(&server, alice).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(bob, "Bob"))
        .await
        .expect("add target member");
    for player in [alice, bob] {
        server
            .connection_manager
            .assign_client_to_room(&player, room_id)
            .await;
    }
    let original_epoch = server.connection_manager.game_data_epoch(&bob).unwrap();
    let room_code = server
        .database
        .get_room_by_id(&room_id)
        .await
        .unwrap()
        .unwrap()
        .code;
    for _ in 0..bob_rx.max_capacity() {
        server
            .message_coordinator
            .send_to_player(&bob, Arc::new(ServerMessage::Pong))
            .await
            .expect("fill target queue");
    }
    let signal = server.handle_signal(&alice, bob, json!({"Offer": "before-leave"}));
    tokio::pin!(signal);
    assert!(futures_util::poll!(&mut signal).is_pending());
    timeout(Duration::from_secs(1), async {
        while server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("owned signal reaches target backpressure");
    assert_eq!(
        server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed),
        1,
        "the signal must reach actual queue backpressure after routing validation"
    );

    let lifecycle = server.connection_manager.client_lifecycle(&bob).unwrap();
    let attempts = lifecycle.lock_attempt_count_for_test();
    let leaving_server = Arc::clone(&server);
    let leave = tokio::spawn(async move {
        leaving_server
            .handle_client_message(&bob, ClientMessage::LeaveRoom)
            .await;
    });
    timeout(
        Duration::from_secs(1),
        lifecycle.wait_for_lock_attempt_after_for_test(attempts),
    )
    .await
    .expect("ordinary leave must reach its lifecycle");
    // This current-thread worker holds its lifecycle and reaches the room gate
    // before yielding. The target cannot leave while signal admission is parked.
    assert_eq!(server.get_client_room(&bob).await, Some(room_id));
    assert!(server
        .database
        .get_room_players(&room_id)
        .await
        .unwrap()
        .iter()
        .any(|player| player.id == bob));
    assert!(!leave.is_finished());
    for _ in 0..bob_rx.max_capacity() {
        assert!(matches!(
            recv(&mut bob_rx).await.as_ref(),
            ServerMessage::Pong
        ));
    }
    signal.await;
    assert!(
        matches!(recv(&mut bob_rx).await.as_ref(), ServerMessage::Signal {from, signal, ..}
        if *from == alice && signal == &json!({"Offer": "before-leave"}))
    );
    timeout(Duration::from_secs(1), leave)
        .await
        .expect("leave completes after admission")
        .expect("leave worker succeeds");
    assert!(matches!(
        recv(&mut bob_rx).await.as_ref(),
        ServerMessage::RoomLeft
    ));
    assert!(
        matches!(recv(&mut alice_rx).await.as_ref(), ServerMessage::PlayerLeft {player_id, ..}
        if *player_id == bob)
    );
    assert_eq!(server.get_client_room(&bob).await, None);
    server
        .handle_signal(&alice, bob, json!({"Offer": "after-leave"}))
        .await;
    assert_eq!(
        error_code(recv(&mut alice_rx).await.as_ref()),
        Some(ErrorCode::SignalTargetNotFound)
    );
    let departed_queue = bob_rx.try_recv();
    assert!(matches!(
        departed_queue,
        Err(mpsc::error::TryRecvError::Empty)
    ));

    server
        .handle_join_room(
            &bob,
            "webrtc-game".into(),
            Some(room_code),
            "Bob".into(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    assert!(matches!(
        recv(&mut bob_rx).await.as_ref(),
        ServerMessage::RoomJoined(_)
    ));
    for receiver in [&mut alice_rx, &mut bob_rx] {
        loop {
            let rejoin_event = receiver.try_recv();
            let message = match rejoin_event {
                Ok(message) => message,
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => panic!("rejoined queue closed"),
            };
            assert!(
                matches!(message.as_ref(),
                ServerMessage::PlayerJoined { player } if player.id == bob)
                    || matches!(message.as_ref(), ServerMessage::LobbyStateChanged {
                    lobby_state: LobbyState::Lobby, ready_players, all_ready: false
                } if ready_players.is_empty()),
                "unexpected rejoin event: {message:?}"
            );
        }
    }
    assert_eq!(server.get_client_room(&bob).await, Some(room_id));
    assert!(server.connection_manager.game_data_epoch(&bob).unwrap() > original_epoch);
    server
        .handle_signal(&alice, bob, json!({"Offer": "after-rejoin"}))
        .await;
    assert!(
        matches!(recv(&mut bob_rx).await.as_ref(), ServerMessage::Signal {from, signal, ..}
        if *from == alice && signal == &json!({"Offer": "after-rejoin"}))
    );
    assert_silent(&mut alice_rx).await;
    assert_silent(&mut bob_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_waiting_on_plan_gate_cannot_cross_target_incarnations() {
    let server = create_test_server().await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    let room_id = server
        .get_client_room(&alice)
        .await
        .expect("pair is room-routed");
    let publication_guard = server
        .message_coordinator
        .lock_room_event_mutation(&room_id)
        .await;
    let mut signal_task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server
                .handle_signal(&alice, bob, json!({ "IceCandidate": "old-epoch" }))
                .await;
        })
    };
    assert!(timeout(Duration::from_millis(20), &mut signal_task)
        .await
        .is_err());
    // Force an incarnation bump so the parked signal's captured target stamp
    // can no longer match the live assignment.
    server
        .connection_manager
        .bump_game_data_epoch_for_test(&bob);
    drop(publication_guard);
    signal_task.await.expect("signal task must not panic");

    assert_eq!(
        error_code(recv(&mut alice_rx).await.as_ref()),
        Some(ErrorCode::SignalTargetNotFound)
    );
    assert_silent(&mut bob_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_target_fallback_requires_the_current_room_assignment() {
    let server = create_test_server().await;
    let (alice, _alice_rx, bob, _bob_rx) = webrtc_pair_in_room(&server).await;
    let signal_room = server
        .get_client_room(&alice)
        .await
        .expect("pair is room-routed");

    for (target_room, expected) in [(signal_room, true), (uuid::Uuid::new_v4(), false)] {
        server
            .connection_manager
            .assign_client_to_room(&bob, target_room)
            .await;
        assert_eq!(
            server
                .signal_target_is_routed_after_gate(None, &bob, signal_room)
                .await,
            expected,
            "fallback routing must compare the target's post-gate room"
        );
    }
}

/// Drain lifecycle/broadcast events a hydration or spectator join can emit,
/// failing on anything unexpected so signal-assertions below stay exact.
async fn drain_hydration_events(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) {
    loop {
        match timeout(Duration::from_millis(150), receiver.recv()).await {
            Err(_elapsed) => return,
            Ok(None) => panic!("channel closed while draining hydration events"),
            Ok(Some(message)) => match message.as_ref() {
                ServerMessage::PlayerJoined { .. }
                | ServerMessage::PlayerLeft { .. }
                | ServerMessage::NewSpectatorJoined { .. }
                | ServerMessage::SpectatorLeft { .. }
                | ServerMessage::SpectatorDisconnected { .. } => continue,
                other => panic!("unexpected event while draining: {other:?}"),
            },
        }
    }
}

/// A sender pruned from coordinator room routing while its connection
/// assignment and delivery handle survive (e.g. a slow-consumer prune landing
/// between the pre-gate snapshot and the under-gate revalidation) must get a
/// coded rejection naming the routing change — and the signal must reach
/// neither the target nor the relayed counter.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn sender_unrouted_in_room_routing_while_gated_is_rejected_not_relayed() {
    let server = create_test_server().await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    let relayed_before = server.metrics.signals_relayed.load(Ordering::Relaxed);

    // Prune only the sender's coordinator routing membership (the same
    // `register_local_client(.., None, ..)` re-route the spectator transition
    // and slow-consumer paths use): the delivery handle survives, so the
    // rejection is still deliverable, and every pre-gate (room assignment,
    // v3 + WebRTC negotiation, target stamp) passes.
    server
        .connection_manager
        .advance_delivery_generation(&alice)
        .await;

    server
        .handle_signal(&alice, bob, json!({ "candidate": "ice" }))
        .await;

    match recv(&mut alice_rx).await.as_ref() {
        ServerMessage::Error {
            message,
            error_code: Some(ErrorCode::NotInRoom),
            ..
        } => {
            assert!(
                message.contains("no longer routed"),
                "rejection must name the routing revalidation: {message}"
            );
        }
        other => panic!("expected sender-routing-changed rejection, got {other:?}"),
    }
    assert_silent(&mut bob_rx).await;
    assert_eq!(
        server.metrics.signals_relayed.load(Ordering::Relaxed),
        relayed_before,
        "an unrouted sender's signal must not count as relayed"
    );
}

/// Spectators are structurally outside the player signaling plane: their
/// socket carries no room assignment (so they cannot send), and they hold no
/// coordinator room routing (so they cannot be targeted). Pin both directions
/// so a future spectator-routing change cannot silently open the signal path.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn spectators_cannot_send_or_receive_webrtc_signals() {
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    let (spectator, mut spectator_rx) = register_client(&server).await;
    for player in [alice, bob] {
        server.set_client_protocol(&player, v3_webrtc());
    }

    let room_id = create_db_room(&server, alice).await;
    let room_code = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .code;
    for player in [alice, bob] {
        server
            .connection_manager
            .assign_client_to_room(&player, room_id)
            .await;
    }

    server
        .handle_join_as_spectator(
            &spectator,
            "webrtc-game".to_string(),
            room_code,
            "Observer".to_string(),
            None,
        )
        .await;
    match recv(&mut spectator_rx).await.as_ref() {
        ServerMessage::SpectatorJoined(_) => {}
        other => panic!("expected SpectatorJoined, got {other:?}"),
    }
    drain_hydration_events(&mut alice_rx).await;
    drain_hydration_events(&mut bob_rx).await;

    // A spectator cannot send: gate 1 sees no room assignment on the socket.
    server
        .handle_signal(&spectator, alice, json!({ "Offer": "sdp" }))
        .await;
    match recv(&mut spectator_rx).await.as_ref() {
        ServerMessage::Error {
            error_code: Some(ErrorCode::NotInRoom),
            ..
        } => {}
        other => panic!("expected spectator-send rejection, got {other:?}"),
    }
    assert_silent(&mut alice_rx).await;

    // A spectator cannot be targeted: same-room enforcement refuses before
    // any delivery.
    server
        .handle_signal(&alice, spectator, json!({ "Offer": "sdp" }))
        .await;
    match recv(&mut alice_rx).await.as_ref() {
        ServerMessage::Error {
            error_code: Some(ErrorCode::SignalTargetNotFound),
            ..
        } => {}
        other => panic!("expected spectator-target rejection, got {other:?}"),
    }
    assert_silent(&mut spectator_rx).await;

    // The seated pair itself still relays, isolating the refusals to
    // spectator status rather than a general signal-path break.
    server
        .handle_signal(&alice, bob, json!({ "Offer": "sdp" }))
        .await;
    match recv(&mut bob_rx).await.as_ref() {
        ServerMessage::Signal { from, .. } => assert_eq!(*from, alice),
        other => panic!("expected Signal, got {other:?}"),
    }
    assert_silent(&mut alice_rx).await;
    assert_silent(&mut spectator_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_restores_room_membership_plan_and_webrtc_pairing() {
    // Reconnect re-entry consults the sticky session and refreshes every v3
    // member. The actor gets its plan in phase zero; incumbents get the
    // lifecycle boundary in phase zero and their authoritative plan in phase
    // one. Fresh TURN credentials prove this is a new plan, not cached state.
    let turn = TurnConfig {
        enabled: true,
        static_auth_secret: "super-secret".to_string(),
        urls: vec![TURN_URL.to_string()],
        stun_urls: vec![TURN_STUN_URL.to_string()],
        credential_ttl_secs: TURN_CREDENTIAL_TTL_SECS,
    };
    let server = create_test_server_with_session_and_turn(mesh_session_config(), turn).await;
    let mut fixture = setup_mesh_reconnect(&server, 16, 16, true).await;
    let late_before = server
        .metrics
        .session_plans_late_join
        .load(Ordering::Relaxed);
    let credentials_before = server
        .metrics
        .turn_credentials_issued
        .load(Ordering::Relaxed);

    let reconnected = server
        .handle_reconnect(
            &fixture.current,
            &fixture.reconnecting,
            &fixture.room_id,
            &fixture.token,
        )
        .await;
    assert!(reconnected, "valid reconnect should report success");

    // The incarnation epoch resumes at `last_epoch + 1` (the pre-disconnect
    // value 1 captured for `register_disconnection` above), so a recipient that
    // stayed connected sees the reconnector's `(epoch, seq)` stream keep
    // increasing across the reconnect instead of colliding at the first
    // incarnation's `(1, …)`.
    assert_eq!(
        server
            .connection_manager
            .game_data_epoch(&fixture.reconnecting),
        Some(2),
        "reconnect must resume the incarnation epoch at last_epoch + 1"
    );

    match recv(&mut fixture.current_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => {
            assert_eq!(payload.player_id, fixture.reconnecting);
            assert!(
                payload
                    .current_players
                    .iter()
                    .any(|player| player.id == fixture.reconnecting),
                "reconnected payload should include restored player membership"
            );
        }
        other => panic!("expected Reconnected, got {other:?}"),
    }

    match recv(&mut fixture.existing_rx).await.as_ref() {
        ServerMessage::PlayerReconnected { player_id, .. } => {
            assert_eq!(*player_id, fixture.reconnecting)
        }
        other => panic!("expected PlayerReconnected, got {other:?}"),
    }

    let reconnecting_flag = match recv(&mut fixture.current_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => {
            assert_eq!(plan.topology, Topology::Mesh);
            assert_eq!(plan.transport, Transport::WebRtc);
            assert_eq!(plan.peers.len(), 1);
            assert_eq!(plan.peers[0].player_id, fixture.existing);
            let turn = plan
                .ice_servers
                .iter()
                .find(|server| server.username.is_some())
                .expect("reconnector gets a freshly minted TURN credential");
            assert!(turn
                .username
                .as_deref()
                .is_some_and(|username| username.ends_with(&fixture.reconnecting.to_string())));
            plan.peers[0].initiate
        }
        other => panic!("reconnecting expected SessionPlan after reconnect, got {other:?}"),
    };
    // The incumbent's phase-one plan follows its phase-zero lifecycle event.
    let existing_flag = match recv(&mut fixture.existing_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => {
            assert_eq!(plan.topology, Topology::Mesh);
            assert_eq!(plan.transport, Transport::WebRtc);
            assert_eq!(plan.peers.len(), 1);
            assert_eq!(plan.peers[0].player_id, fixture.reconnecting);
            let turn = plan
                .ice_servers
                .iter()
                .find(|server| server.username.is_some())
                .expect("incumbent gets a freshly minted TURN credential");
            assert!(turn
                .username
                .as_deref()
                .is_some_and(|username| username.ends_with(&fixture.existing.to_string())));
            plan.peers[0].initiate
        }
        other => panic!("existing expected refreshed SessionPlan, got {other:?}"),
    };
    assert_ne!(existing_flag, reconnecting_flag);
    assert_eq!(
        server
            .metrics
            .session_plans_late_join
            .load(Ordering::Relaxed),
        late_before + 1,
        "one reconnect refresh publication is counted once"
    );
    assert_eq!(
        server
            .metrics
            .turn_credentials_issued
            .load(Ordering::Relaxed),
        credentials_before + 2,
        "fresh per-recipient TURN credentials are counted for both v3 members"
    );

    assert_silent(&mut fixture.current_rx).await;
    assert_silent(&mut fixture.existing_rx).await;

    let members = server
        .database
        .get_room_players(&fixture.room_id)
        .await
        .expect("room players");
    assert!(
        members
            .iter()
            .any(|player| player.id == fixture.reconnecting),
        "reconnected player must be restored in room storage for future pairing"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_authority_restore_is_live_and_replay_visible() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let (authority, _old_authority_rx) = register_client(&server).await;
    let (existing, mut existing_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    for player in [authority, existing, current] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    let room_id = create_db_room_with_max(&server, authority, 2).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(existing, "existing"))
        .await
        .expect("add incumbent");
    for player in [authority, existing] {
        server
            .connection_manager
            .assign_client_to_room(&player, room_id)
            .await;
    }
    finalize_db_room(&server, &room_id, &[authority, existing]).await;
    store_active_plan(&server, room_id, Topology::Mesh, Transport::WebRtc, None);
    let authority_info = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("read authority room")
        .expect("room exists")
        .players
        .get(&authority)
        .cloned()
        .expect("authority member exists");
    let manager = server.reconnection_manager().expect("reconnection enabled");
    let replay_waiter = PlayerId::new_v4();
    manager
        .register_disconnection(
            replay_waiter,
            room_id,
            false,
            Some(player_info(replay_waiter, "replay-waiter")),
            0,
        )
        .await;
    let token = manager
        .register_disconnection(
            authority,
            room_id,
            true,
            Some(authority_info),
            server
                .connection_manager
                .game_data_epoch(&authority)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &authority)
        .await
        .expect("remove disconnected authority")
        .expect("authority was present");
    server.connection_manager.remove_client(&authority);
    server
        .message_coordinator
        .unregister_local_client(&authority)
        .await
        .expect("unroute disconnected authority");

    assert!(
        server
            .handle_reconnect(&current, &authority, &room_id, &token)
            .await
    );
    assert!(matches!(
        recv(&mut current_rx).await.as_ref(),
        ServerMessage::Reconnected(payload) if payload.is_authority
    ));
    assert!(matches!(
        recv(&mut existing_rx).await.as_ref(),
        ServerMessage::PlayerReconnected { player_id, player: Some(player), .. }
            if *player_id == authority && player.id == authority && player.is_authority
    ));
    assert!(matches!(
        recv(&mut current_rx).await.as_ref(),
        ServerMessage::SessionPlan(_)
    ));
    assert!(matches!(
        recv(&mut existing_rx).await.as_ref(),
        ServerMessage::SessionPlan(_)
    ));
    assert!(matches!(
        recv(&mut current_rx).await.as_ref(),
        ServerMessage::AuthorityChanged { authority_player: Some(player), you_are_authority: true } if *player == authority
    ));
    assert!(matches!(
        recv(&mut existing_rx).await.as_ref(),
        ServerMessage::AuthorityChanged { authority_player: Some(player), you_are_authority: false } if *player == authority
    ));
    assert_eq!(
        server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("read restored room")
            .expect("room remains")
            .authority_player,
        Some(authority)
    );
    let replay = manager.get_missed_events(&room_id, 0).await;
    assert!(replay.events.iter().any(|message| matches!(
        message,
        ServerMessage::AuthorityChanged { authority_player: Some(player), you_are_authority: false } if *player == authority
    )));
}

/// A `Reconnected` frame must not carry a buffered `AuthorityChanged` that its
/// own snapshot contradicts. The departure of an authority now records a
/// cleared-authority event, and that member's own reconnect re-grants the role,
/// so the replay would otherwise assert "authority is vacant" inside the frame
/// that says "you are the authority".
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_replay_drops_authority_events_the_snapshot_supersedes() {
    assert_reconnect_replay_snapshot_contract(true).await;
}

/// The frozen v2 wire retains peer endpoints. V3 strips them in the socket
/// writer, so endpoint loss is a v2 serialization-level counterexample only.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_v2_snapshot_replaces_historical_peer_metadata() {
    assert_reconnect_replay_snapshot_contract(false).await;
}

async fn assert_reconnect_replay_snapshot_contract(recipient_supports_v3: bool) {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let (authority, _old_authority_rx) = register_client(&server).await;
    let (existing, mut _existing_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    for player in [authority, existing, current] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    if !recipient_supports_v3 {
        // A v3 player can use its known credential after negotiating v2 on the
        // replacement connection. Only that recipient's wire shape changes.
        server.set_client_protocol(&current, NegotiatedProtocol::default());
    }
    let room_id = create_db_room_with_max(&server, authority, 2).await;
    server
        .connection_manager
        .assign_client_to_room(&authority, room_id)
        .await;
    let authority_info = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("read authority room")
        .expect("room exists")
        .players
        .get(&authority)
        .cloned()
        .expect("authority member exists");
    let manager = server.reconnection_manager().expect("reconnection enabled");
    let token = manager
        .register_disconnection(
            authority,
            room_id,
            true,
            Some(authority_info),
            server
                .connection_manager
                .game_data_epoch(&authority)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &authority)
        .await
        .expect("remove disconnected authority")
        .expect("authority was present");
    server.connection_manager.remove_client(&authority);
    server
        .message_coordinator
        .unregister_local_client(&authority)
        .await
        .expect("unroute disconnected authority");
    // The departure that vacated the role is buffered for replay. Another
    // player then joins during the authority's absence.
    manager
        .record_room_event(
            &room_id,
            &ServerMessage::AuthorityChanged {
                authority_player: None,
                you_are_authority: false,
            },
        )
        .await;
    server
        .database
        .add_player_to_room(&room_id, player_info(existing, "existing"))
        .await
        .expect("add incumbent during the reconnect window");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    manager
        .record_room_event(
            &room_id,
            &ServerMessage::PlayerJoined {
                player: player_info(existing, "existing"),
            },
        )
        .await;

    let mut historical_reconnect_player = player_info(existing, "historical reconnect");
    historical_reconnect_player.epoch = Some(1);
    historical_reconnect_player.seq = Some(0);
    manager
        .record_room_event(
            &room_id,
            &ServerMessage::PlayerReconnected {
                player_id: existing,
                epoch: Some(1),
                player: Some(Box::new(historical_reconnect_player)),
                sender_index: None,
            },
        )
        .await;

    // Peer metadata can change without a replayable control event. This
    // history is older than the snapshot even when no replay event was lost.
    let fresh_endpoint = ConnectionInfo::Direct {
        host: "127.0.0.1".to_string(),
        port: 7777,
    };
    server
        .handle_provide_connection_info(&existing, fresh_endpoint.clone())
        .await;

    assert!(
        server
            .handle_reconnect(&current, &authority, &room_id, &token)
            .await
    );

    let response = recv(&mut current_rx).await;
    match response.as_ref() {
        ServerMessage::Reconnected(payload) => {
            if !recipient_supports_v3 {
                // V2 Reconnected goes through plain JSON serialization in the
                // production writer. The builder already stripped v3 fields. This
                // round trip tests the emitted shape without claiming TCP receipt.
                let wire_response: ServerMessage = serde_json::from_slice(
                    &serde_json::to_vec(response.as_ref()).expect("serialize v2 Reconnected"),
                )
                .expect("decode v2 Reconnected");
                let ServerMessage::Reconnected(wire_payload) = wire_response else {
                    panic!("serialized response must remain Reconnected");
                };
                let payload = wire_payload.as_ref();
                let snapshot_player = payload
                    .current_players
                    .iter()
                    .find(|player| player.id == existing)
                    .expect("the current snapshot contains the incumbent");
                let historical_player = payload
                    .missed_events
                    .iter()
                    .find_map(|event| match event {
                        ServerMessage::PlayerJoined { player } if player.id == existing => {
                            Some(player)
                        }
                        _ => None,
                    })
                    .expect("the buffered join remains available as history");
                assert!(historical_player.connection_info.is_none());
                assert_eq!(
                    serde_json::to_value(&snapshot_player.connection_info)
                        .expect("serialize snapshot"),
                    serde_json::to_value(&fresh_endpoint).expect("serialize fresh endpoint"),
                    "the snapshot must carry metadata supplied after the buffered join"
                );
                // Negative control: the old documented snapshot-then-replay
                // algorithm replaces a current PlayerInfo with the historical join.
                let mut client_players: std::collections::HashMap<_, _> = payload
                    .current_players
                    .iter()
                    .map(|player| (player.id, player.clone()))
                    .collect();
                client_players.insert(existing, historical_player.clone());
                assert!(
                    client_players[&existing].connection_info.is_none(),
                    "applying the historical join after the snapshot loses the endpoint"
                );
                // The corrected contract makes the current snapshot the final
                // replacement, regardless of whether clients processed history.
                client_players = payload
                    .current_players
                    .iter()
                    .map(|player| (player.id, player.clone()))
                    .collect();
                assert_eq!(
                    serde_json::to_value(&client_players[&existing].connection_info)
                        .expect("serialize reconciled endpoint"),
                    serde_json::to_value(&fresh_endpoint).expect("serialize fresh endpoint")
                );
            }
            let (event_epoch, metadata) = payload
                .missed_events
                .iter()
                .find_map(|event| match event {
                    ServerMessage::PlayerReconnected {
                        player_id,
                        epoch,
                        player: Some(player),
                        ..
                    } if *player_id == existing => Some((*epoch, player)),
                    _ => None,
                })
                .expect("historical reconnect metadata remains informational replay");
            assert_eq!(event_epoch, recipient_supports_v3.then_some(1));
            assert_eq!(metadata.epoch, event_epoch);
            assert_eq!(metadata.seq, recipient_supports_v3.then_some(0));
            assert_eq!(metadata.connected_at.is_some(), !recipient_supports_v3);
            assert_eq!(
                payload.replay,
                recipient_supports_v3.then_some(crate::protocol::ReplayStatus::Complete)
            );
            assert!(
                payload.is_authority,
                "the restored member holds the vacant role again"
            );
            assert!(
                !payload.missed_events.iter().any(|event| matches!(
                    event,
                    ServerMessage::AuthorityChanged {
                        authority_player: None,
                        ..
                    }
                )),
                "a superseded cleared-authority event must not contradict the snapshot: {:?}",
                payload.missed_events
            );
            assert!(
                payload
                    .missed_events
                    .iter()
                    .any(|event| matches!(event, ServerMessage::PlayerJoined { .. })),
                "authority filtering must preserve other historical control events: {:?}",
                payload.missed_events
            );
        }
        other => panic!("expected Reconnected, got {other:?}"),
    }
}

/// A reconnecting member's stored snapshot is a pre-disconnect record, not a
/// live authority claim: the room's `authority_player` decides who is flagged.
/// Restoring the snapshot verbatim while a successor holds authority would put
/// two `is_authority` members in every membership payload.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_does_not_restore_authority_taken_by_a_successor() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let (authority, _old_authority_rx) = register_client(&server).await;
    let (successor, mut successor_rx) = register_client(&server).await;
    let (current, _current_rx) = register_client(&server).await;
    for player in [authority, successor, current] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    let room_id = create_db_room_with_max(&server, authority, 2).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(successor, "successor"))
        .await
        .expect("add successor");
    for player in [authority, successor] {
        server
            .connection_manager
            .assign_client_to_room(&player, room_id)
            .await;
    }
    let authority_info = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("read authority room")
        .expect("room exists")
        .players
        .get(&authority)
        .cloned()
        .expect("authority member exists");
    assert!(
        authority_info.is_authority,
        "fixture precondition: the disconnecting member is the stored authority"
    );
    let manager = server.reconnection_manager().expect("reconnection enabled");
    let token = manager
        .register_disconnection(
            authority,
            room_id,
            true,
            Some(authority_info),
            server
                .connection_manager
                .game_data_epoch(&authority)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &authority)
        .await
        .expect("remove disconnected authority")
        .expect("authority was present");
    server.connection_manager.remove_client(&authority);
    server
        .message_coordinator
        .unregister_local_client(&authority)
        .await
        .expect("unroute disconnected authority");

    // The successor claims the vacant authority before the original returns.
    let outcome = server
        .database
        .request_room_authority(&room_id, &successor, true)
        .await
        .expect("successor authority request");
    assert!(
        outcome.granted(),
        "successor must take vacant authority: {:?}",
        outcome.denial()
    );

    assert!(
        server
            .handle_reconnect(&current, &authority, &room_id, &token)
            .await
    );

    assert!(matches!(recv(&mut successor_rx).await.as_ref(),
        ServerMessage::PlayerReconnected { player_id, player: Some(player), .. }
            if *player_id == authority && !player.is_authority));
    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("read room after reconnect")
        .expect("room remains");
    assert_eq!(
        room.authority_player,
        Some(successor),
        "the successor keeps authority across the original member's reconnect"
    );
    let flagged: Vec<PlayerId> = room
        .players
        .values()
        .filter(|player| player.is_authority)
        .map(|player| player.id)
        .collect();
    assert_eq!(
        flagged,
        vec![successor],
        "exactly the room's authority_player may carry the stored is_authority flag"
    );
}

/// A storage failure on the reconnect authority grant must not fail the
/// attempt or strand the membership: the reconnect completes degraded (live
/// member, vacant role) and the member's NEXT reconnect re-runs the grant.
/// Authority restoration is best-effort because the membership row — the part
/// a rejection would have to roll back — is already durable when the grant
/// runs; failing after it would owe a removal to storage that just failed.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_authority_grant_storage_failure_completes_degraded_and_recovers() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let (authority, _old_authority_rx) = register_client(&server).await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    for player in [authority, existing, current] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    let room_id = create_db_room_with_max(&server, authority, 2).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(existing, "existing"))
        .await
        .expect("add incumbent");
    for player in [authority, existing] {
        server
            .connection_manager
            .assign_client_to_room(&player, room_id)
            .await;
    }
    let authority_info = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("read authority room")
        .expect("room exists")
        .players
        .get(&authority)
        .cloned()
        .expect("authority member exists");
    assert!(
        authority_info.is_authority,
        "fixture precondition: the disconnecting member is the stored authority"
    );
    let manager = server.reconnection_manager().expect("reconnection enabled");
    let token = manager
        .register_disconnection(
            authority,
            room_id,
            true,
            Some(authority_info.clone()),
            server
                .connection_manager
                .game_data_epoch(&authority)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &authority)
        .await
        .expect("remove disconnected authority")
        .expect("authority was present");
    server.connection_manager.remove_client(&authority);
    server
        .message_coordinator
        .unregister_local_client(&authority)
        .await
        .expect("unroute disconnected authority");

    let database = server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("in-memory test database");
    database.fail_next_request_room_authority_for_test();

    assert!(
        server
            .handle_reconnect(&current, &authority, &room_id, &token)
            .await,
        "an authority-grant storage failure must not fail the reconnect"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => {
            assert!(
                !payload.is_authority,
                "the degraded reconnect must not present the vacant authority as held"
            );
        }
        other => panic!("expected degraded Reconnected frame, got {other:?}"),
    }
    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("read restored room")
        .expect("room remains");
    assert_eq!(
        room.authority_player, None,
        "the failed grant must leave the role vacant, not silently held"
    );
    assert!(
        room.players.contains_key(&authority),
        "the degraded reconnect still restores the membership"
    );

    // The recovery path: the member disconnects again and the next reconnect
    // re-runs the grant against the still-vacant role.
    let authority_info = room
        .players
        .get(&authority)
        .cloned()
        .expect("restored member row");
    let token = manager
        .register_disconnection(
            authority,
            room_id,
            true,
            Some(authority_info),
            server
                .connection_manager
                .game_data_epoch(&authority)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &authority)
        .await
        .expect("remove authority for the recovery cycle")
        .expect("member was present");
    server.connection_manager.remove_client(&authority);
    server
        .message_coordinator
        .unregister_local_client(&authority)
        .await
        .expect("unroute for the recovery cycle");
    let (retry, mut retry_rx) = register_client(&server).await;
    server.set_client_protocol(&retry, v3_webrtc());

    assert!(
        server
            .handle_reconnect(&retry, &authority, &room_id, &token)
            .await,
        "the recovery reconnect succeeds"
    );
    assert!(matches!(
        recv(&mut retry_rx).await.as_ref(),
        ServerMessage::Reconnected(payload) if payload.is_authority
    ));
    assert_eq!(
        server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("read recovered room")
            .expect("room remains")
            .authority_player,
        Some(authority),
        "the next reconnect re-runs the grant and restores the authority"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn aborted_reconnect_publication_finishes_both_ordered_phases() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_mesh_reconnect(&server, 16, 1, true).await;
    let caller = {
        let server = Arc::clone(&server);
        let current = fixture.current;
        let reconnecting = fixture.reconnecting;
        let room_id = fixture.room_id;
        let token = fixture.token.clone();
        tokio::spawn(async move {
            server
                .handle_reconnect(&current, &reconnecting, &room_id, &token)
                .await
        })
    };
    timeout(Duration::from_secs(1), async {
        while server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("actor plan waits behind its one-slot Reconnected baseline");
    caller.abort();
    caller
        .await
        .expect_err("test aborts only the caller awaiting the owned reconnect");

    assert!(matches!(
        recv(&mut fixture.current_rx).await.as_ref(),
        ServerMessage::Reconnected(_)
    ));
    assert!(matches!(
        recv(&mut fixture.current_rx).await.as_ref(),
        ServerMessage::SessionPlan(_)
    ));
    assert!(matches!(
        recv(&mut fixture.existing_rx).await.as_ref(),
        ServerMessage::PlayerReconnected { player_id, .. }
            if *player_id == fixture.reconnecting
    ));
    assert!(matches!(
        recv(&mut fixture.existing_rx).await.as_ref(),
        ServerMessage::SessionPlan(_)
    ));
    assert!(server.connection_manager.has_client(&fixture.reconnecting));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_retries_after_slow_incumbent_with_current_routed_members() {
    let server = create_test_server_with_config(ServerConfig {
        websocket_config: WebSocketConfig {
            slow_consumer_timeout_ms: 10,
            ..WebSocketConfig::default()
        },
        ..ServerConfig::default()
    })
    .await;
    let mut fixture = setup_mesh_reconnect(&server, 1, 16, true).await;
    assert!(server
        .message_coordinator
        .try_send_to_player(&fixture.existing, Arc::new(ServerMessage::Pong))
        .await
        .expect("prefill incumbent queue"));

    assert!(
        server
            .handle_reconnect(
                &fixture.current,
                &fixture.reconnecting,
                &fixture.room_id,
                &fixture.token,
            )
            .await
    );

    assert!(matches!(
        recv(&mut fixture.current_rx).await.as_ref(),
        ServerMessage::Reconnected(_)
    ));
    match recv(&mut fixture.current_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => {
            assert_eq!(plan.topology, Topology::Mesh);
            assert!(
                plan.peers.is_empty(),
                "retry must rebuild against the routed actor-only membership"
            );
        }
        other => panic!("actor expected rebuilt SessionPlan, got {other:?}"),
    }
    assert!(matches!(
        recv(&mut fixture.existing_rx).await.as_ref(),
        ServerMessage::Pong
    ));
    assert_silent(&mut fixture.existing_rx).await;
    let routed = server
        .message_coordinator
        .routed_player_ids(&fixture.room_id)
        .await
        .expect("routing lookup")
        .expect("actor remains routed");
    assert_eq!(routed, vec![fixture.reconnecting]);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_transaction_failure_emits_terminal_boundary() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_mesh_reconnect(&server, 16, 16, true).await;
    server
        .message_coordinator
        .fail_room_transactions_for_test(true);

    assert!(
        server
            .handle_reconnect(
                &fixture.current,
                &fixture.reconnecting,
                &fixture.room_id,
                &fixture.token,
            )
            .await,
        "restored baseline remains observable before publication fails closed"
    );
    server
        .message_coordinator
        .fail_room_transactions_for_test(false);

    let next_token = match recv(&mut fixture.current_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => payload
            .reconnection_token
            .clone()
            .expect("restored v3 actor receives its next reconnect token"),
        other => panic!("expected restored baseline, got {other:?}"),
    };
    assert!(matches!(
        recv(&mut fixture.existing_rx).await.as_ref(),
        ServerMessage::PlayerReconnected { player_id, .. }
            if *player_id == fixture.reconnecting
    ));
    assert!(matches!(
        recv(&mut fixture.existing_rx).await.as_ref(),
        ServerMessage::PlayerLeft { player_id, epoch: Some(_), final_seq: Some(_) }
            if *player_id == fixture.reconnecting
    ));
    assert!(
        !server.connection_manager.has_client(&fixture.reconnecting),
        "reconnect publication failure explicitly unregisters detached test connections"
    );
    assert_eq!(server.get_client_room(&fixture.reconnecting).await, None);
    let disconnected = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&fixture.reconnecting, &fixture.room_id, &next_token)
        .await
        .expect("the newly advertised reconnect token remains claimable");
    assert_eq!(disconnected.player_id, fixture.reconnecting);
    assert!(disconnected.player_info.is_some());
    let terminated = fixture.current_rx.try_recv();
    assert!(matches!(
        terminated,
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn missing_reconnect_publication_snapshot_preserves_open_then_terminal_order() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_mesh_reconnect(&server, 16, 16, true).await;
    server.fail_retain_room_publication_snapshot_for_test(true);

    assert!(
        server
            .handle_reconnect(
                &fixture.current,
                &fixture.reconnecting,
                &fixture.room_id,
                &fixture.token,
            )
            .await
    );
    server.fail_retain_room_publication_snapshot_for_test(false);

    assert!(matches!(
        recv(&mut fixture.current_rx).await.as_ref(),
        ServerMessage::Reconnected(payload)
            if payload.lobby_state == LobbyState::Finalized
    ));
    let opening_epoch = match recv(&mut fixture.existing_rx).await.as_ref() {
        ServerMessage::PlayerReconnected {
            player_id,
            epoch: Some(epoch),
            player: None,
            ..
        } if *player_id == fixture.reconnecting => *epoch,
        other => panic!("incumbent expected PlayerReconnected, got {other:?}"),
    };
    match recv(&mut fixture.existing_rx).await.as_ref() {
        ServerMessage::PlayerLeft {
            player_id,
            epoch: Some(epoch),
            final_seq: Some(_),
        } => {
            assert_eq!(*player_id, fixture.reconnecting);
            assert_eq!(*epoch, opening_epoch);
        }
        other => panic!("incumbent expected matching PlayerLeft, got {other:?}"),
    }
    assert!(!server.connection_manager.has_client(&fixture.reconnecting));
    let terminal_channel = timeout(Duration::from_secs(1), fixture.current_rx.recv())
        .await
        .expect("terminated reconnect channel closes promptly");
    assert!(terminal_channel.is_none());
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closed_actor_before_commit_still_publishes_canonical_lifecycle() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_mesh_reconnect(&server, 16, 1, true).await;
    server.set_client_protocol(&fixture.existing, v3_webrtc_host());
    server.set_client_protocol(&fixture.current, v3_webrtc_host());
    store_active_plan(
        &server,
        fixture.room_id,
        Topology::Host,
        Transport::WebRtc,
        Some(fixture.reconnecting),
    );
    let replans_before = server
        .metrics
        .session_replans_emitted
        .load(Ordering::Relaxed);
    let replay = server.reconnection_manager().expect("reconnection enabled");
    replay
        .register_disconnection(PlayerId::new_v4(), fixture.room_id, false, None, 0)
        .await;
    let reconnect = {
        let server = Arc::clone(&server);
        let current = fixture.current;
        let reconnecting = fixture.reconnecting;
        let room_id = fixture.room_id;
        let token = fixture.token.clone();
        tokio::spawn(async move {
            server
                .handle_reconnect(&current, &reconnecting, &room_id, &token)
                .await
        })
    };
    timeout(Duration::from_secs(1), async {
        while server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("actor plan reaches reservation backpressure");
    drop(fixture.current_rx);

    assert!(reconnect.await.expect("reconnect task does not panic"));
    assert!(matches!(
        recv(&mut fixture.existing_rx).await.as_ref(),
        ServerMessage::PlayerReconnected { player_id, .. }
            if *player_id == fixture.reconnecting
    ));
    assert!(matches!(
        recv(&mut fixture.existing_rx).await.as_ref(),
        ServerMessage::PlayerLeft { player_id, .. }
            if *player_id == fixture.reconnecting
    ));
    match recv(&mut fixture.existing_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => {
            assert_eq!(plan.topology, Topology::Host);
            assert_eq!(plan.host, Some(fixture.existing));
        }
        other => panic!("terminal departure must trigger incumbent replan, got {other:?}"),
    }
    let missed = replay.get_missed_events(&fixture.room_id, 0).await;
    assert_eq!(
        missed
            .events
            .iter()
            .filter(|event| matches!(
                event,
                ServerMessage::PlayerReconnected { player_id, .. }
                    if *player_id == fixture.reconnecting
            ))
            .count(),
        1,
        "fallback records the opening lifecycle boundary exactly once"
    );
    assert_eq!(
        missed
            .events
            .iter()
            .filter(|event| matches!(
                event,
                ServerMessage::PlayerLeft { player_id, .. }
                    if *player_id == fixture.reconnecting
            ))
            .count(),
        1,
        "automatic teardown records the matching terminal boundary exactly once"
    );
    assert_eq!(
        server
            .active_session_plan(&fixture.room_id)
            .expect("replan stores the replacement host")
            .host,
        Some(fixture.existing)
    );
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        replans_before + 1
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn actor_close_after_commit_does_not_suppress_incumbent_plan_phase() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_mesh_reconnect(&server, 16, 16, true).await;
    server.connection_manager.remove_client(&fixture.current);
    server
        .message_coordinator
        .unregister_local_client(&fixture.current)
        .await
        .expect("remove legacy temporary route");
    drop(fixture.current_rx);
    let (classified_tx, mut classified_rx) = crate::coordination::outbound_queue::channel(1, 2);
    fixture.current = server
        .connection_manager
        .register_classified_client(
            crate::coordination::DeliverySender::classified(classified_tx),
            crate::coordination::ConnectionCloseSignal::detached(),
            next_addr(),
            server.instance_id,
        )
        .await
        .expect("register classified reconnect actor");
    server.set_client_protocol(&fixture.current, v3_webrtc());
    let replay = server.reconnection_manager().expect("reconnection enabled");
    replay
        .register_disconnection(PlayerId::new_v4(), fixture.room_id, false, None, 0)
        .await;
    replay.pause_record_room_event_for_test();
    let reconnect = {
        let server = Arc::clone(&server);
        let current = fixture.current;
        let reconnecting = fixture.reconnecting;
        let room_id = fixture.room_id;
        let token = fixture.token.clone();
        tokio::spawn(async move {
            server
                .handle_reconnect(&current, &reconnecting, &room_id, &token)
                .await
        })
    };
    timeout(
        Duration::from_secs(1),
        replay.wait_for_record_room_event_for_test(),
    )
    .await
    .expect("transaction reaches the final replay hook after reservations");
    classified_rx.close();
    replay.release_record_room_event_for_test();

    assert!(reconnect.await.expect("reconnect task does not panic"));
    assert!(matches!(
        recv(&mut fixture.existing_rx).await.as_ref(),
        ServerMessage::PlayerReconnected { player_id, .. }
            if *player_id == fixture.reconnecting
    ));
    assert!(matches!(
        recv(&mut fixture.existing_rx).await.as_ref(),
        ServerMessage::SessionPlan(_)
    ));
    assert_eq!(
        replay
            .get_missed_events(&fixture.room_id, 0)
            .await
            .events
            .iter()
            .filter(|event| matches!(event, ServerMessage::PlayerReconnected { .. }))
            .count(),
        1
    );
    assert!(
        server
            .metrics
            .websocket_deliveries_channel_closed
            .load(Ordering::Relaxed)
            >= 1,
        "the actor plan is the degraded post-hook frame"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn finalized_reconnect_without_sticky_plan_emits_explicit_relay_refresh() {
    let server = create_test_server().await;
    let mut fixture = setup_mesh_reconnect(&server, 16, 16, true).await;
    server.active_session_plans.remove(&fixture.room_id);

    assert!(
        server
            .handle_reconnect(
                &fixture.current,
                &fixture.reconnecting,
                &fixture.room_id,
                &fixture.token,
            )
            .await
    );
    assert!(matches!(
        recv(&mut fixture.current_rx).await.as_ref(),
        ServerMessage::Reconnected(_)
    ));
    let actor_plan = match recv(&mut fixture.current_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => plan.clone(),
        other => panic!("actor expected relay SessionPlan, got {other:?}"),
    };
    assert!(matches!(
        recv(&mut fixture.existing_rx).await.as_ref(),
        ServerMessage::PlayerReconnected { .. }
    ));
    let incumbent_plan = match recv(&mut fixture.existing_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => plan.clone(),
        other => panic!("incumbent expected relay SessionPlan, got {other:?}"),
    };
    for plan in [actor_plan, incumbent_plan] {
        assert_eq!(plan.topology, Topology::Relay);
        assert_eq!(plan.transport, Transport::Relay);
        assert!(plan.peers.is_empty());
        assert!(plan.ice_servers.is_empty());
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn waiting_reconnect_publishes_lifecycle_without_session_plan() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let mut fixture = setup_mesh_reconnect(&server, 16, 16, false).await;
    let late_before = server
        .metrics
        .session_plans_late_join
        .load(Ordering::Relaxed);

    assert!(
        server
            .handle_reconnect(
                &fixture.current,
                &fixture.reconnecting,
                &fixture.room_id,
                &fixture.token,
            )
            .await
    );
    match recv(&mut fixture.current_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => {
            assert_eq!(payload.lobby_state, LobbyState::Waiting)
        }
        other => panic!("actor expected Reconnected, got {other:?}"),
    }
    assert!(matches!(
        recv(&mut fixture.existing_rx).await.as_ref(),
        ServerMessage::PlayerReconnected { .. }
    ));
    assert_silent(&mut fixture.current_rx).await;
    assert_silent(&mut fixture.existing_rx).await;
    assert_eq!(
        server
            .metrics
            .session_plans_late_join
            .load(Ordering::Relaxed),
        late_before,
        "pre-finalized reconnects do not emit or count SessionPlan"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_preserves_join_time_but_clears_old_peer_endpoint() {
    let server = create_test_server().await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;

    let room_id = create_db_room(&server, existing).await;
    let mut reconnecting_info = player_info(reconnecting, "reconnecting");
    reconnecting_info.connected_at = Some(
        reconnecting_info
            .connected_at
            .expect("fixture carries a join timestamp")
            - jiff::SignedDuration::from_hours(1),
    );
    let original_connected_at = reconnecting_info.connected_at;
    reconnecting_info.connection_info = Some(Box::new(ConnectionInfo::Direct {
        host: "old-network.example".to_string(),
        port: 7777,
    }));
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(
            reconnecting,
            room_id,
            false,
            Some(reconnecting_info),
            server
                .connection_manager
                .game_data_epoch(&reconnecting)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    let _ = server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await;

    assert!(
        server
            .handle_reconnect(&current, &reconnecting, &room_id, &token)
            .await,
        "reconnect should restore the saved membership"
    );
    assert!(matches!(
        recv(&mut current_rx).await.as_ref(),
        ServerMessage::Reconnected(_)
    ));

    let restored = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .players
        .get(&reconnecting)
        .cloned()
        .expect("reconnected player is restored");
    assert_eq!(
        restored.connected_at, original_connected_at,
        "reconnect must restore the saved PlayerInfo ordering timestamp"
    );
    assert_eq!(restored.name, "reconnecting");
    assert!(
        restored.connection_info.is_none(),
        "the new socket must not inherit the old socket's peer endpoint: {restored:?}"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_room_full_failure_releases_claim_for_retry() {
    let server = create_test_server().await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (filler, _filler_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    server.set_client_protocol(&existing, v3_webrtc());
    server.set_client_protocol(&current, v3_webrtc());

    let room_id = create_db_room_with_max(&server, existing, 2).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(
            reconnecting,
            room_id,
            false,
            Some(reconnecting_info),
            // Mirror production: capture the connection's real pre-disconnect
            // incarnation epoch (non-zero once it has joined a room), so the
            // reconnect resumes at `epoch + 1` instead of colliding at 1.
            server
                .connection_manager
                .game_data_epoch(&reconnecting)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    let _ = server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await;

    server
        .database
        .add_player_to_room(&room_id, player_info(filler, "filler"))
        .await
        .expect("add filler player");
    server
        .connection_manager
        .assign_client_to_room(&filler, room_id)
        .await;

    let first_attempt = server
        .handle_reconnect(&current, &reconnecting, &room_id, &token)
        .await;
    assert!(!first_attempt, "full room reconnect attempt must fail");
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { error_code, .. } => {
            assert_eq!(*error_code, ErrorCode::RoomFull);
        }
        other => panic!("expected ReconnectionFailed(RoomFull), got {other:?}"),
    }
    server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&reconnecting, &room_id, &token)
        .await
        .expect("failed room-full attempt must release claim for retry");

    server
        .database
        .remove_player_from_room(&room_id, &filler)
        .await
        .expect("remove filler player");
    server.connection_manager.clear_room_assignment(&filler);

    let second_attempt = server
        .handle_reconnect(&current, &reconnecting, &room_id, &token)
        .await;
    assert!(
        second_attempt,
        "same token should succeed after room has space"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => {
            assert_eq!(payload.player_id, reconnecting);
        }
        other => panic!("expected Reconnected after retry, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_name_taken_by_new_member_rejects_without_spending_token() {
    let server = create_test_server().await;
    let (anchor, _anchor_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (replacement, mut replacement_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    let room_id = create_db_room_with_max(&server, anchor, 4).await;
    let room_code = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room read")
        .expect("room exists")
        .code;
    let reconnecting_info = player_info(reconnecting, "Straße");
    server
        .database
        .add_player_to_room(&room_id, player_info(anchor, "Anchor"))
        .await
        .expect("seat anchor");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("seat original member");
    for player in [anchor, reconnecting] {
        server
            .connection_manager
            .assign_client_to_room(&player, room_id)
            .await;
    }
    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(reconnecting, room_id, false, Some(reconnecting_info), 0)
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove old seat");
    server.connection_manager.remove_client(&reconnecting);
    server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await
        .expect("unroute old socket");

    server
        .handle_join_room(
            &replacement,
            "webrtc-game".to_string(),
            Some(room_code),
            "STRASSE".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    assert!(
        matches!(
            recv(&mut replacement_rx).await.as_ref(),
            ServerMessage::RoomJoined(_)
        ),
        "the replacement may take a name that no seated player uses"
    );

    assert!(
        !server
            .handle_reconnect(&current, &reconnecting, &room_id, &token)
            .await
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { reason, error_code } => {
            assert_eq!(reason, "Player name already exists in this room");
            assert_eq!(*error_code, ErrorCode::ReconnectionFailed);
        }
        other => panic!("expected name-conflict rejection, got {other:?}"),
    }
    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room read")
        .expect("room remains");
    assert_eq!(room.players.len(), 2);
    assert!(room.players.contains_key(&anchor));
    assert!(room.players.contains_key(&replacement));
    assert!(!room.players.contains_key(&reconnecting));
    assert!(server.connection_manager.has_client(&current));
    assert!(!server.connection_manager.has_client(&reconnecting));
    server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&reconnecting, &room_id, &token)
        .await
        .expect("name conflict must release the token for retry");

    server.leave_room_locked(&replacement, false).await;
    assert!(
        server
            .handle_reconnect(&current, &reconnecting, &room_id, &token)
            .await,
        "the same token can restore the original name after the conflict leaves"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => {
            assert_eq!(payload.player_id, reconnecting);
            assert!(payload
                .current_players
                .iter()
                .any(|player| player.id == reconnecting && player.name == "Straße"));
        }
        other => panic!("expected Reconnected after retry, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_room_deleted_during_restore_is_classified_room_not_found() {
    // Inactive-room GC deleting the room between the lane-held existence
    // recheck and the membership write must be reported truthfully: parity
    // with the join path's reclassification, `ROOM_NOT_FOUND`, not a storage
    // fault. The database's one-shot injection performs the deletion inside
    // the membership write, which is the only difference from the success
    // flow.
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator: Arc<dyn MessageCoordinator> = Arc::new(InMemoryMessageCoordinator::new());
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            enable_reconnection: true,
            ..ServerConfig::default()
        },
        coordinator,
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    server.set_client_protocol(&existing, v3_webrtc());
    server.set_client_protocol(&current, v3_webrtc());

    let room_id = create_db_room_with_max(&server, existing, 2).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(
            reconnecting,
            room_id,
            false,
            Some(reconnecting_info),
            server
                .connection_manager
                .game_data_epoch(&reconnecting)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    let _ = server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await;

    database.delete_room_during_next_add_for_test();

    let attempt = server
        .handle_reconnect(&current, &reconnecting, &room_id, &token)
        .await;
    assert!(!attempt, "reconnect into a deleted room must fail");
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { error_code, .. } => {
            assert_eq!(*error_code, ErrorCode::RoomNotFound);
        }
        other => panic!("expected ReconnectionFailed(RoomNotFound), got {other:?}"),
    }
    assert!(
        server
            .reconnection_manager()
            .expect("reconnection enabled")
            .validate_reconnection(&reconnecting, &room_id, &token)
            .await
            .is_ok(),
        "the failed attempt must release the claim for retry"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_membership_restore_storage_error_releases_claim_for_retry() {
    // A transient storage fault on the membership-restore write (the room
    // demonstrably still exists) must be refused as a retryable storage
    // error: the claim is released unspent, the roster is untouched, and the
    // same token reconnects once storage recovers. The room-deleted sibling
    // above covers the `ROOM_NOT_FOUND` reclassification of the same match
    // arm; this pins its plain storage-fault branch end to end.
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator: Arc<dyn MessageCoordinator> = Arc::new(InMemoryMessageCoordinator::new());
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            enable_reconnection: true,
            ..ServerConfig::default()
        },
        coordinator,
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    server.set_client_protocol(&existing, v3_webrtc());
    server.set_client_protocol(&current, v3_webrtc());

    let room_id = create_db_room_with_max(&server, existing, 2).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(
            reconnecting,
            room_id,
            false,
            Some(reconnecting_info),
            server
                .connection_manager
                .game_data_epoch(&reconnecting)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    let _ = server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await;

    database.fail_next_add_player_to_room_for_test();

    assert!(
        !server
            .handle_reconnect(&current, &reconnecting, &room_id, &token)
            .await,
        "a storage fault on the restore write must fail the attempt"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { error_code, .. } => {
            assert_eq!(*error_code, ErrorCode::StorageError);
        }
        other => panic!("expected ReconnectionFailed(StorageError), got {other:?}"),
    }
    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room readable")
        .expect("room present");
    assert!(
        !room.players.contains_key(&reconnecting),
        "the failed restore must not leave a restored roster row"
    );
    assert_eq!(
        room.players.len(),
        1,
        "only the incumbent member remains after the failed restore"
    );
    server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&reconnecting, &room_id, &token)
        .await
        .expect("the failed attempt must release the claim for retry");

    assert!(
        server
            .handle_reconnect(&current, &reconnecting, &room_id, &token)
            .await,
        "the same token reconnects once storage recovers"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => {
            assert_eq!(payload.player_id, reconnecting);
            assert!(payload
                .current_players
                .iter()
                .any(|player| player.id == reconnecting));
        }
        other => panic!("expected Reconnected on retry, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_during_shutdown_drain_is_rejected_with_server_draining() {
    let server = create_test_server().await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    server.set_client_protocol(&existing, v3_webrtc());
    server.set_client_protocol(&current, v3_webrtc());

    let room_id = create_db_room(&server, existing).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(reconnecting, room_id, false, Some(reconnecting_info), 0)
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    let _ = server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await;

    // The reconnecting socket upgraded before the drain flipped, so its
    // Reconnect still arrives inside the grace window on a live route.
    let drain = server.begin_shutdown_drain();
    assert!(drain.started_by_this_call, "test owns the drain window");

    let admitted = server
        .handle_reconnect(&current, &reconnecting, &room_id, &token)
        .await;
    assert!(
        !admitted,
        "reconnect admission must be refused while the server is draining"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { error_code, .. } => {
            assert_eq!(*error_code, ErrorCode::ServerDraining);
        }
        other => panic!("expected ReconnectionFailed(ServerDraining), got {other:?}"),
    }
    server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&reconnecting, &room_id, &token)
        .await
        .expect("drain rejection must not consume the one-time token");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_restoring_membership_refuses_shutdown_drain_and_releases_token() {
    let server = create_test_server().await;
    let (existing, mut existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    let room_id = create_db_room(&server, existing).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add player");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;
    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(reconnecting, room_id, false, Some(reconnecting_info), 0)
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove player");
    server.connection_manager.remove_client(&reconnecting);
    server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await
        .expect("unroute player");

    let database = server
        .database()
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory database");
    database.pause_next_add_player_for_test();
    let reconnect_server = Arc::clone(&server);
    let retry_token = token.clone();
    let reconnect_task = tokio::spawn(async move {
        reconnect_server
            .handle_reconnect(&current, &reconnecting, &room_id, &token)
            .await
    });
    timeout(
        Duration::from_secs(1),
        database.wait_for_paused_add_player_for_test(),
    )
    .await
    .expect("reconnect reaches membership write");
    assert!(server.begin_shutdown_drain().started_by_this_call);
    database.release_paused_add_player_for_test();
    assert!(!timeout(Duration::from_secs(2), reconnect_task)
        .await
        .expect("reconnect finishes")
        .expect("task lives"));
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { error_code, .. } => {
            assert_eq!(*error_code, ErrorCode::ServerDraining)
        }
        other => panic!("expected ServerDraining, got {other:?}"),
    }
    assert!(!server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room read")
        .expect("room exists")
        .players
        .contains_key(&reconnecting));
    assert!(!server.connection_manager.has_client(&reconnecting));
    assert!(server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&reconnecting, &room_id, &retry_token)
        .await
        .is_ok());
    assert_silent(&mut existing_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_claim_survives_expiry_during_membership_restore() {
    let server = create_test_server_with_config(ServerConfig {
        reconnection_window: Duration::from_secs(1),
        ..ServerConfig::default()
    })
    .await;
    let (existing, mut existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (expired_sibling, _sibling_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    let room_id = create_db_room(&server, existing).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add player");
    server
        .database
        .add_player_to_room(&room_id, player_info(expired_sibling, "expired sibling"))
        .await
        .expect("add sibling");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&expired_sibling, room_id)
        .await;
    let manager = server.reconnection_manager().expect("reconnection enabled");
    let token = manager
        .register_disconnection(reconnecting, room_id, false, Some(reconnecting_info), 0)
        .await;
    manager
        .register_disconnection(expired_sibling, room_id, false, None, 0)
        .await;
    server.connection_manager.remove_client(&expired_sibling);
    server
        .message_coordinator
        .unregister_local_client(&expired_sibling)
        .await
        .expect("unroute sibling");
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove player");
    server.connection_manager.remove_client(&reconnecting);
    server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await
        .expect("unroute player");

    let database = server
        .database()
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory database");
    database.pause_next_add_player_for_test();
    let reconnect_server = Arc::clone(&server);
    let reconnect_task = tokio::spawn(async move {
        reconnect_server
            .handle_reconnect(&current, &reconnecting, &room_id, &token)
            .await
    });
    timeout(
        Duration::from_secs(1),
        database.wait_for_paused_add_player_for_test(),
    )
    .await
    .expect("reconnect reaches membership write after claiming token");

    tokio::time::advance(Duration::from_secs(2)).await;
    let mut cleanup = Box::pin(server.cleanup_expired_reconnections());
    assert!(
        futures_util::poll!(&mut cleanup).is_pending(),
        "expiry cleanup must wait for the room's in-flight membership restore"
    );
    assert!(manager.has_pending_reconnection(&expired_sibling).await);
    assert!(manager.has_pending_reconnection(&reconnecting).await);
    assert!(manager
        .rooms_with_active_reconnections()
        .await
        .contains(&room_id));

    database.release_paused_add_player_for_test();
    assert!(timeout(Duration::from_secs(2), reconnect_task)
        .await
        .expect("reconnect finishes")
        .expect("task lives"));
    assert_eq!(
        cleanup.await,
        1,
        "maintenance must remove the expired sibling but retain the claimed seat"
    );
    assert!(!manager.has_pending_reconnection(&expired_sibling).await);
    assert!(!server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room read")
        .expect("room exists")
        .players
        .contains_key(&expired_sibling));
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => {
            assert_eq!(payload.player_id, reconnecting);
            assert_eq!(payload.room_id, room_id);
        }
        other => panic!("expected Reconnected, got {other:?}"),
    }
    assert!(matches!(
        recv(&mut existing_rx).await.as_ref(),
        ServerMessage::PlayerReconnected { player_id, .. } if *player_id == reconnecting
    ));
    assert!(server.connection_manager.has_client(&reconnecting));
    assert!(!server.connection_manager.has_client(&current));
    assert!(server
        .message_coordinator
        .try_send_to_player(&reconnecting, Arc::new(ServerMessage::Pong))
        .await
        .expect("restored route send"));
    assert!(matches!(
        recv(&mut current_rx).await.as_ref(),
        ServerMessage::Pong
    ));
    assert!(server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room read")
        .expect("room exists")
        .players
        .contains_key(&reconnecting));
    assert!(!manager.has_pending_reconnection(&reconnecting).await);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_waiting_for_baseline_capacity_refuses_shutdown_drain() {
    let server = create_test_server().await;
    let (existing, mut existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client_with_queue_capacity(&server, 1).await;
    let room_id = create_db_room(&server, existing).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add player");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;
    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(reconnecting, room_id, false, Some(reconnecting_info), 0)
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove player");
    server.connection_manager.remove_client(&reconnecting);
    server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await
        .expect("unroute player");
    assert!(server
        .message_coordinator
        .try_send_to_player(&current, Arc::new(ServerMessage::Pong))
        .await
        .expect("prefill response queue"));

    let retry_token = token.clone();
    let reconnect_server = Arc::clone(&server);
    let reconnect_task = tokio::spawn(async move {
        reconnect_server
            .handle_reconnect(&current, &reconnecting, &room_id, &token)
            .await
    });
    timeout(Duration::from_secs(1), async {
        while server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("baseline waits for outbound capacity");
    assert!(server.begin_shutdown_drain().started_by_this_call);
    timeout(Duration::from_secs(1), async {
        loop {
            if server
                .reconnection_manager()
                .expect("reconnection enabled")
                .validate_reconnection(&reconnecting, &room_id, &retry_token)
                .await
                .is_ok()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("drain releases the claim even while response capacity is full");
    assert!(matches!(
        recv(&mut current_rx).await.as_ref(),
        ServerMessage::Pong
    ));
    assert!(!timeout(Duration::from_secs(2), reconnect_task)
        .await
        .expect("reconnect finishes")
        .expect("task lives"));
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { error_code, .. } => {
            assert_eq!(*error_code, ErrorCode::ServerDraining)
        }
        other => panic!("expected ServerDraining, got {other:?}"),
    }
    assert!(server.connection_manager.has_client(&current));
    assert!(!server.connection_manager.has_client(&reconnecting));
    assert!(!server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room read")
        .expect("room exists")
        .players
        .contains_key(&reconnecting));
    assert!(server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&reconnecting, &room_id, &retry_token)
        .await
        .is_ok());
    assert_silent(&mut existing_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_on_a_reaper_pinned_socket_is_refused_and_preserves_the_token() {
    let server = create_test_server().await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    server.set_client_protocol(&existing, v3_webrtc());
    server.set_client_protocol(&current, v3_webrtc());

    let room_id = create_db_room(&server, existing).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(reconnecting, room_id, false, Some(reconnecting_info), 0)
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    let _ = server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await;

    // Reaper-vs-reconnect race: the activity reaper pinned the claiming
    // (transient) socket for inactivity just before its Reconnect frame was
    // processed. The close signal is shared across the identity swap, so
    // admitting the claim would kill the freshly restored connection with a
    // stale 4003 and tear its membership back out.
    server
        .connection_manager
        .request_close_for(&current, crate::coordination::CloseReason::ActivityTimeout);

    let admitted = server
        .handle_reconnect(&current, &reconnecting, &room_id, &token)
        .await;
    assert!(
        !admitted,
        "reconnect admission must be refused when the claiming socket already carries a per-socket close"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { error_code, .. } => {
            assert_eq!(*error_code, ErrorCode::ReconnectionFailed);
        }
        other => panic!("expected ReconnectionFailed, got {other:?}"),
    }
    assert!(
        !server.connection_manager.has_client(&reconnecting),
        "refusal must not publish the restored identity"
    );
    assert!(
        server.connection_manager.has_client(&current),
        "refusal must restore the transient entry so the reaper's eviction tears down only that socket"
    );
    server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&reconnecting, &room_id, &token)
        .await
        .expect("pinned-close refusal must not consume the one-time token");

    // A retry from a fresh (unpinned) socket succeeds with the same token.
    let (retry_socket, mut retry_rx) = register_client(&server).await;
    server.set_client_protocol(&retry_socket, v3_webrtc());
    let retried = server
        .handle_reconnect(&retry_socket, &reconnecting, &room_id, &token)
        .await;
    assert!(
        retried,
        "the preserved token must reconnect successfully from an unpinned socket"
    );
    match recv(&mut retry_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => {
            assert_eq!(payload.player_id, reconnecting);
            assert_eq!(payload.room_id, room_id);
        }
        other => panic!("expected Reconnected after retry, got {other:?}"),
    }
}

/// A room that used every compact sender index (#2049) refuses a reconnect
/// with `RECONNECTION_FAILED` before the identity swap. The token stays
/// spendable: a retry reconnects when the room has an index again.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_into_a_room_that_used_every_sender_index_preserves_the_token() {
    let server = create_test_server().await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    server.set_client_protocol(&existing, v3_webrtc());
    server.set_client_protocol(&current, v3_webrtc());

    let room_id = create_db_room(&server, existing).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    for player_id in [existing, reconnecting] {
        server
            .connection_manager
            .assign_client_to_room(&player_id, room_id)
            .await;
    }
    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(reconnecting, room_id, false, Some(reconnecting_info), 0)
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await
        .expect("unroute old socket");

    server
        .connection_manager
        .set_next_sender_index_for_test(room_id, u64::from(u32::MAX) + 1);
    let admitted = server
        .handle_reconnect(&current, &reconnecting, &room_id, &token)
        .await;
    assert!(!admitted, "an exhausted room refuses the reconnect");
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { reason, error_code } => {
            assert_eq!(*error_code, ErrorCode::ReconnectionFailed);
            assert!(reason.contains("sender index"), "{reason}");
        }
        other => panic!("expected ReconnectionFailed, got {other:?}"),
    }
    assert!(!server.connection_manager.has_client(&reconnecting));
    assert!(server.connection_manager.has_client(&current));
    assert!(
        !server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room read")
            .expect("room exists")
            .players
            .contains_key(&reconnecting),
        "the refusal restores no membership"
    );
    server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&reconnecting, &room_id, &token)
        .await
        .expect("the refusal must not consume the token");

    // One index left: the same token reconnects and takes it.
    server
        .connection_manager
        .set_next_sender_index_for_test(room_id, u64::from(u32::MAX));
    assert!(
        server
            .handle_reconnect(&current, &reconnecting, &room_id, &token)
            .await
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => assert_eq!(payload.player_id, reconnecting),
        other => panic!("expected Reconnected after retry, got {other:?}"),
    }
    assert_eq!(
        server
            .connection_manager
            .current_relay_stamp_in_room(&reconnecting, &room_id)
            .expect("restored")
            .sender_index,
        u32::MAX
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn stale_reaper_snapshot_cannot_close_a_restored_reconnect() {
    let server = create_test_server().await;
    let (existing, mut existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    let room_id = create_db_room(&server, existing).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    for player_id in [existing, reconnecting] {
        server
            .connection_manager
            .assign_client_to_room(&player_id, room_id)
            .await;
    }
    let manager = server.reconnection_manager().expect("reconnection enabled");
    let token = manager
        .register_disconnection(reconnecting, room_id, false, Some(reconnecting_info), 0)
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await
        .expect("unroute old socket");

    let ping_timeout = Duration::from_secs(1);
    tokio::time::advance(ping_timeout + Duration::from_nanos(1)).await;
    let reaper_snapshot = server
        .connection_manager
        .collect_expired_clients(ping_timeout);
    let candidate = *reaper_snapshot
        .iter()
        .find(|player_id| **player_id == current)
        .expect("the transient socket must be in the reaper snapshot");

    assert!(
        server
            .handle_reconnect(&current, &reconnecting, &room_id, &token)
            .await
    );
    assert!(matches!(
        recv(&mut current_rx).await.as_ref(),
        ServerMessage::Reconnected { .. }
    ));
    assert!(matches!(
        recv(&mut existing_rx).await.as_ref(),
        ServerMessage::PlayerReconnected { player_id, .. } if *player_id == reconnecting
    ));

    // Process the captured candidate through the reaper's farewell and
    // fallback close paths. Other expired clients are separate loop entries.
    let should_send = || {
        server
            .connection_manager
            .request_activity_timeout_if_expired(&candidate, ping_timeout)
    };
    assert!(
        !server
            .send_farewell_to_player_if(
                &candidate,
                "Activity timeout".to_string(),
                Some(ErrorCode::ActivityTimeout),
                &should_send,
            )
            .await
    );
    assert!(!server
        .connection_manager
        .request_activity_timeout_if_expired(&candidate, ping_timeout));
    assert!(!server.connection_manager.has_client(&current));
    assert!(server.connection_manager.has_client(&reconnecting));
    assert_eq!(server.get_client_room(&reconnecting).await, Some(room_id));
    assert!(server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room read")
        .expect("room remains")
        .players
        .contains_key(&reconnecting));
    assert!(!manager.has_pending_reconnection(&reconnecting).await);
    assert!(server
        .message_coordinator
        .try_send_to_player(&reconnecting, Arc::new(ServerMessage::Pong))
        .await
        .expect("restored route is available"));
    assert!(matches!(
        recv(&mut current_rx).await.as_ref(),
        ServerMessage::Pong
    ));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_during_teardown_preserves_token_for_retry() {
    let server = create_test_server().await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;

    let room_id = create_db_room(&server, existing).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(reconnecting, "reconnecting"))
        .await
        .expect("add reconnecting player");
    for player_id in [existing, reconnecting] {
        server
            .connection_manager
            .assign_client_to_room(&player_id, room_id)
            .await;
    }

    // Production v3 joins pre-issue the token that disconnect later arms. Seed
    // that same state directly so the test knows the exact wire token before
    // opening the deterministic teardown gate.
    let manager = server.reconnection_manager().expect("reconnection enabled");
    let token = manager.pre_issue_token(reconnecting, room_id).await;
    let gate = server.install_reconnect_teardown_test_gate();
    let teardown = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server.disconnect_client(&reconnecting).await;
        })
    };

    timeout(Duration::from_secs(5), gate.wait_until_armed())
        .await
        .expect("disconnect must arm the reconnect record before the deterministic gate");
    assert!(
        manager.has_pending_reconnection(&reconnecting).await,
        "the gated teardown must have armed a pending reconnect record"
    );
    assert!(
        server.connection_manager.has_client(&reconnecting),
        "the old connection must still be registered at the teardown boundary"
    );

    let first_attempt = server
        .handle_reconnect(&current, &reconnecting, &room_id, &token)
        .await;
    assert!(
        !first_attempt,
        "reconnect during teardown must reject while the old connection is registered"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { error_code, .. } => {
            assert_eq!(*error_code, ErrorCode::PlayerAlreadyConnected);
        }
        other => panic!("expected PlayerAlreadyConnected during teardown, got {other:?}"),
    }
    manager
        .validate_reconnection(&reconnecting, &room_id, &token)
        .await
        .expect("PlayerAlreadyConnected must leave the reconnect token valid");

    gate.release();
    timeout(Duration::from_secs(5), teardown)
        .await
        .expect("released teardown must complete")
        .expect("teardown task must not panic");
    assert!(
        !server.connection_manager.has_client(&reconnecting),
        "released teardown must remove the old connection"
    );
    assert!(
        manager.has_pending_reconnection(&reconnecting).await,
        "completed teardown must leave the unconsumed record pending"
    );

    let second_attempt = server
        .handle_reconnect(&current, &reconnecting, &room_id, &token)
        .await;
    assert!(
        second_attempt,
        "the same token must succeed after teardown completes"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => {
            assert_eq!(payload.player_id, reconnecting);
            assert_eq!(payload.room_id, room_id);
        }
        other => panic!("expected Reconnected after teardown retry, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn wrong_token_reconnect_during_teardown_preserves_pending_until_retry() {
    let server = create_test_server().await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;

    let room_id = create_db_room(&server, existing).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(reconnecting, "reconnecting"))
        .await
        .expect("add reconnecting player");
    for player_id in [existing, reconnecting] {
        server
            .connection_manager
            .assign_client_to_room(&player_id, room_id)
            .await;
    }

    let manager = server.reconnection_manager().expect("reconnection enabled");
    let token = manager.pre_issue_token(reconnecting, room_id).await;
    let gate = server.install_reconnect_teardown_test_gate();
    let teardown = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server.disconnect_client(&reconnecting).await;
        })
    };

    timeout(Duration::from_secs(5), gate.wait_until_armed())
        .await
        .expect("disconnect must arm the reconnect record before the deterministic gate");
    assert!(
        manager.has_pending_reconnection(&reconnecting).await,
        "the gated teardown must have armed a pending reconnect record"
    );
    assert!(
        server.connection_manager.has_client(&reconnecting),
        "the old connection must still be registered at the teardown boundary"
    );

    let first_attempt = server
        .handle_reconnect(&current, &reconnecting, &room_id, "wrong-token")
        .await;
    assert!(
        !first_attempt,
        "reconnect during teardown must reject while the old connection is registered"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { error_code, .. } => {
            assert_eq!(*error_code, ErrorCode::PlayerAlreadyConnected);
        }
        other => panic!("expected PlayerAlreadyConnected during teardown, got {other:?}"),
    }
    assert!(
        manager.has_pending_reconnection(&reconnecting).await,
        "PlayerAlreadyConnected must leave the pending reconnect record armed"
    );
    manager
        .validate_reconnection(&reconnecting, &room_id, &token)
        .await
        .expect("PlayerAlreadyConnected must leave the reconnect token valid");

    gate.release();
    timeout(Duration::from_secs(5), teardown)
        .await
        .expect("released teardown must complete")
        .expect("teardown task must not panic");
    assert!(
        !server.connection_manager.has_client(&reconnecting),
        "released teardown must remove the old connection"
    );
    assert!(
        manager.has_pending_reconnection(&reconnecting).await,
        "completed teardown must leave the unconsumed record pending"
    );

    let retry_attempt = server
        .handle_reconnect(&current, &reconnecting, &room_id, "wrong-token")
        .await;
    assert!(
        !retry_attempt,
        "retried wrong-token reconnect must keep rejecting"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { error_code, .. } => {
            assert_eq!(*error_code, ErrorCode::ReconnectionTokenInvalid);
        }
        other => panic!("expected ReconnectionTokenInvalid after teardown, got {other:?}"),
    }
    assert!(
        manager.has_pending_reconnection(&reconnecting).await,
        "ReconnectionTokenInvalid must leave the pending reconnect record armed"
    );
    manager
        .validate_reconnection(&reconnecting, &room_id, &token)
        .await
        .expect("wrong-token retries must leave the reconnect token valid");

    let restored = server
        .handle_reconnect(&current, &reconnecting, &room_id, &token)
        .await;
    assert!(
        restored,
        "the valid token must still succeed after wrong-token retries"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => {
            assert_eq!(payload.player_id, reconnecting);
            assert_eq!(payload.room_id, room_id);
        }
        other => panic!("expected Reconnected after wrong-token retries, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_reassign_failure_rolls_back_membership_and_releases_claim() {
    let server = create_test_server().await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, _current_rx) = register_client(&server).await;

    let room_id = create_db_room(&server, existing).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(
            reconnecting,
            room_id,
            false,
            Some(reconnecting_info),
            // Mirror production: capture the connection's real pre-disconnect
            // incarnation epoch (non-zero once it has joined a room), so the
            // reconnect resumes at `epoch + 1` instead of colliding at 1.
            server
                .connection_manager
                .game_data_epoch(&reconnecting)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    let _ = server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await;

    server.connection_manager.remove_client(&current);
    let first_attempt = server
        .handle_reconnect(&current, &reconnecting, &room_id, &token)
        .await;
    assert!(
        !first_attempt,
        "reconnect should fail when temporary connection disappears"
    );

    server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&reconnecting, &room_id, &token)
        .await
        .expect("reassign failure must release claim for retry");
    let members = server
        .database
        .get_room_players(&room_id)
        .await
        .expect("room players");
    assert!(
        !members.iter().any(|player| player.id == reconnecting),
        "failed reassign must roll back restored room membership"
    );

    let (replacement, mut replacement_rx) = register_client(&server).await;
    let second_attempt = server
        .handle_reconnect(&replacement, &reconnecting, &room_id, &token)
        .await;
    assert!(second_attempt, "same token should retry successfully");
    match recv(&mut replacement_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => {
            assert_eq!(payload.player_id, reconnecting);
        }
        other => panic!("expected Reconnected after retry, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_baseline_delivery_failure_rolls_back_and_releases_claim_for_retry() {
    let server = create_test_server_with_config(ServerConfig {
        websocket_config: WebSocketConfig {
            slow_consumer_timeout_ms: 1,
            ..WebSocketConfig::default()
        },
        ..ServerConfig::default()
    })
    .await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client_with_queue_capacity(&server, 1).await;
    server.set_client_protocol(&current, v3_webrtc());

    let room_id = create_db_room(&server, existing).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(
            reconnecting,
            room_id,
            false,
            Some(reconnecting_info),
            server
                .connection_manager
                .game_data_epoch(&reconnecting)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    let _ = server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await;

    assert!(
        server
            .message_coordinator
            .try_send_to_player(&current, Arc::new(ServerMessage::Pong))
            .await
            .expect("prefill current queue"),
        "test setup must fill the one-slot reconnect response queue"
    );

    let first_attempt = server
        .handle_reconnect(&current, &reconnecting, &room_id, &token)
        .await;
    assert!(
        !first_attempt,
        "reconnect must fail when the Reconnected baseline is not queued"
    );
    assert!(
        server.connection_manager.has_client(&current),
        "failed baseline delivery must restore the temporary connection id"
    );
    assert!(
        !server.connection_manager.has_client(&reconnecting),
        "failed baseline delivery must not leave the restored id registered"
    );
    server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&reconnecting, &room_id, &token)
        .await
        .expect("baseline delivery failure must release claim for retry");
    let members = server
        .database
        .get_room_players(&room_id)
        .await
        .expect("room players");
    assert!(
        !members.iter().any(|player| player.id == reconnecting),
        "failed baseline delivery must roll back restored room membership"
    );
    // The queue refusal fires at initial-slot reservation, before the
    // baseline builder runs, so rotation has not happened in this window.
    // This pins the end state only: no credential may survive for an
    // identity the transaction did not restore. (The reject-path discard is
    // a no-op here; the post-rotation windows are recorded in the C1
    // token rotation boundary review.)
    assert!(
        !server
            .reconnection_manager()
            .expect("reconnection enabled")
            .has_pre_issued_token(&reconnecting)
            .await,
        "failed baseline delivery must leave no pre-issued credential for the unrestored identity"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::Pong => {}
        other => panic!("expected the prefilled Pong, got {other:?}"),
    }

    let (replacement, mut replacement_rx) = register_client(&server).await;
    server.set_client_protocol(&replacement, v3_webrtc());
    let second_attempt = server
        .handle_reconnect(&replacement, &reconnecting, &room_id, &token)
        .await;
    assert!(
        second_attempt,
        "same token should retry successfully after baseline delivery failure"
    );
    match recv(&mut replacement_rx).await.as_ref() {
        ServerMessage::Reconnected(payload) => {
            assert_eq!(payload.player_id, reconnecting);
            let rotated = payload
                .reconnection_token
                .as_deref()
                .expect("a v3 retry must surface a rotated reconnection token");
            assert_ne!(
                rotated, token,
                "the delivered retry must rotate the consumed token"
            );
        }
        other => panic!("expected Reconnected after retry, got {other:?}"),
    }
    assert!(
        server
            .reconnection_manager()
            .expect("reconnection enabled")
            .has_pre_issued_token(&reconnecting)
            .await,
        "a delivered retry must pre-issue the fresh token for the next disconnect"
    );
}

/// A failed reconnect after identity reassignment restores the temporary
/// socket's prior epoch, so its next join cannot reuse an earlier epoch (#2172).
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_baseline_delivery_failure_restores_the_transient_epoch() {
    let server = create_test_server_with_config(ServerConfig {
        websocket_config: WebSocketConfig {
            slow_consumer_timeout_ms: 1,
            ..WebSocketConfig::default()
        },
        ..ServerConfig::default()
    })
    .await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, _current_rx) = register_client_with_queue_capacity(&server, 1).await;
    server.set_client_protocol(&current, v3_webrtc());

    let prior_room = crate::protocol::RoomId::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&current, prior_room)
        .await;
    let prior_epoch = server
        .connection_manager
        .game_data_epoch(&current)
        .expect("connected transient");
    assert_eq!(prior_epoch, 1);
    assert!(server
        .connection_manager
        .clear_room_assignment(&current)
        .is_some());
    assert_eq!(
        server.connection_manager.game_data_epoch(&current),
        Some(prior_epoch)
    );

    let room_id = create_db_room(&server, existing).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(
            reconnecting,
            room_id,
            false,
            Some(reconnecting_info),
            server
                .connection_manager
                .game_data_epoch(&reconnecting)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    let _ = server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await;

    assert!(server
        .message_coordinator
        .try_send_to_player(&current, Arc::new(ServerMessage::Pong))
        .await
        .expect("prefill current queue"));

    assert!(
        !server
            .handle_reconnect(&current, &reconnecting, &room_id, &token)
            .await,
        "reconnect must fail when the baseline is not queued"
    );
    assert_eq!(
        server.connection_manager.game_data_epoch(&current),
        Some(prior_epoch),
        "the failed reconnect rollback must restore the transient epoch"
    );

    server
        .connection_manager
        .assign_client_to_room(&current, prior_room)
        .await;
    assert_eq!(
        server.connection_manager.game_data_epoch(&current),
        Some(prior_epoch + 1),
        "a later join must not reuse the prior epoch"
    );
}

// Issue #864: snapshot refusal runs inside the baseline builder, after token
// rotation. It must unwind identity, membership, routing, and that fresh token.
#[tokio::test]
async fn reconnect_oversized_snapshot_rolls_back_rotated_token_and_allows_retry() {
    for correlated in [false, true] {
        let server = create_test_server_with_config(ServerConfig {
            max_message_size: 2048,
            max_signal_bytes: 2048,
            max_outbound_message_size: 4096,
            max_connection_info_bytes: 32,
            ..ServerConfig::default()
        })
        .await;
        let (existing, mut existing_rx) = register_client(&server).await;
        let (reconnecting, _old_rx) = register_client(&server).await;
        let (current, mut current_rx) = register_client(&server).await;
        server.set_client_protocol(&current, v3_webrtc());
        let identity = Arc::new(tokio::sync::RwLock::new(current));
        let operation_id = correlated.then(|| uuid::Uuid::from_u128(864));
        let room_id = create_db_room_with_max(&server, existing, 64).await;
        server
            .connection_manager
            .assign_client_to_room(&existing, room_id)
            .await;
        let reconnecting_info = player_info(reconnecting, "Reconnecting");
        server
            .database
            .add_player_to_room(&room_id, reconnecting_info.clone())
            .await
            .unwrap();
        server
            .connection_manager
            .assign_client_to_room(&reconnecting, room_id)
            .await;
        let manager = server.reconnection_manager().expect("reconnection enabled");
        let token = manager
            .register_disconnection(
                reconnecting,
                room_id,
                false,
                Some(reconnecting_info),
                server
                    .connection_manager
                    .game_data_epoch(&reconnecting)
                    .unwrap_or(0),
            )
            .await;
        server
            .database
            .remove_player_from_room(&room_id, &reconnecting)
            .await
            .unwrap();
        server.connection_manager.remove_client(&reconnecting);
        server
            .message_coordinator
            .unregister_local_client(&reconnecting)
            .await
            .unwrap();

        // Legal membership count and short names: the fresh snapshot itself
        // exceeds the byte cap, even with no replay events to omit.
        let mut extra_peers = Vec::new();
        for index in 0..40 {
            let (peer, rx) = register_client(&server).await;
            server
                .database
                .add_player_to_room(&room_id, player_info(peer, &format!("Peer{index:02}")))
                .await
                .unwrap();
            server
                .connection_manager
                .assign_client_to_room(&peer, room_id)
                .await;
            extra_peers.push((peer, rx));
        }
        assert!(manager
            .get_missed_events(&room_id, 0)
            .await
            .events
            .is_empty());
        assert!(!manager.has_pre_issued_token(&reconnecting).await);
        assert!(
            !server
                .handle_reconnect_with_identity_operation(
                    &current,
                    &reconnecting,
                    &room_id,
                    &token,
                    Arc::clone(&identity),
                    operation_id,
                )
                .await,
            "oversized snapshot must reject before the old token is consumed"
        );
        let failure = recv(&mut current_rx).await;
        let failure = match failure.as_ref() {
            ServerMessage::RoomOperationResult {
                operation_id: actual_id,
                result,
            } if correlated => {
                assert_eq!(Some(*actual_id), operation_id);
                let crate::protocol::RoomOperationResult::ReconnectionFailed { error_code, .. } =
                    result.as_ref()
                else {
                    panic!("expected correlated reconnect refusal: {result:?}");
                };
                error_code
            }
            ServerMessage::ReconnectionFailed { error_code, .. } if !correlated => error_code,
            other => panic!("expected reconnect refusal: {other:?}"),
        };
        assert_eq!(failure, &ErrorCode::ReconnectionFailed);
        assert_eq!(
            *identity.read().await,
            current,
            "restore the socket identity"
        );
        assert!(server.connection_manager.has_client(&current));
        assert!(!server.connection_manager.has_client(&reconnecting));
        assert_eq!(server.get_client_room(&current).await, None);
        assert!(!server
            .database
            .get_room_players(&room_id)
            .await
            .unwrap()
            .iter()
            .any(|player| player.id == reconnecting));
        assert!(!server
            .message_coordinator
            .routed_player_ids(&room_id)
            .await
            .unwrap()
            .unwrap()
            .contains(&reconnecting));
        manager
            .validate_reconnection(&reconnecting, &room_id, &token)
            .await
            .expect("old token remains usable");
        assert!(
            !manager.has_pre_issued_token(&reconnecting).await,
            "discard the token rotated inside the rejected builder"
        );
        let peer_announcement = existing_rx.try_recv();
        assert!(
            matches!(peer_announcement, Err(mpsc::error::TryRecvError::Empty)),
            "refused restore must not announce a reconnect"
        );

        for (peer, _rx) in extra_peers {
            server
                .database
                .remove_player_from_room(&room_id, &peer)
                .await
                .unwrap();
            server.connection_manager.remove_client(&peer);
            server
                .message_coordinator
                .unregister_local_client(&peer)
                .await
                .unwrap();
        }
        assert!(
            server
                .handle_reconnect_with_identity_operation(
                    &current,
                    &reconnecting,
                    &room_id,
                    &token,
                    Arc::clone(&identity),
                    operation_id,
                )
                .await,
            "retry the same token after the snapshot fits"
        );
        let success = recv(&mut current_rx).await;
        let payload = match success.as_ref() {
            ServerMessage::RoomOperationResult {
                operation_id: actual_id,
                result,
            } if correlated => {
                assert_eq!(Some(*actual_id), operation_id);
                let crate::protocol::RoomOperationResult::Reconnected(payload) = result.as_ref()
                else {
                    panic!("expected correlated reconnect success: {result:?}");
                };
                payload
            }
            ServerMessage::Reconnected(payload) if !correlated => payload,
            other => panic!("expected reconnect success: {other:?}"),
        };
        assert_eq!(payload.player_id, reconnecting);
        assert_eq!(payload.current_players.len(), 2);
        assert!(payload.missed_events.is_empty());
        assert_ne!(
            payload
                .reconnection_token
                .as_deref()
                .expect("rotated token"),
            token
        );
        assert_eq!(*identity.read().await, reconnecting);
        assert!(manager.has_pre_issued_token(&reconnecting).await);
        assert!(
            manager
                .validate_reconnection(&reconnecting, &room_id, &token)
                .await
                .is_err(),
            "successful retry consumes the old token"
        );
    }
}

// Regression #836: disconnect metadata must not include a credential fragment.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn disconnect_registration_logs_metadata_without_credential_fragments() {
    use std::io::Write;
    use std::sync::Mutex;
    use tracing::instrument::WithSubscriber;

    #[derive(Clone)]
    struct LogWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log lock").extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let server = create_test_server().await;
    let (player, _receiver) = register_client(&server).await;
    let room_id = create_db_room(&server, player).await;
    server
        .connection_manager
        .assign_client_to_room(&player, room_id)
        .await;
    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .pre_issue_token(player, room_id)
        .await;
    let output = Arc::new(Mutex::new(Vec::new()));
    let writer = LogWriter(Arc::clone(&output));
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || writer.clone())
        .finish();
    assert!(
        server
            .register_disconnection_for_reconnect(
                &player,
                room_id,
                true,
                player_info(player, "log-safe-player"),
            )
            .with_subscriber(subscriber)
            .await
    );
    let log = String::from_utf8(output.lock().expect("log lock").clone()).expect("UTF-8 log");
    assert!(log.contains("Player disconnection registered for reconnection"));
    assert!(log.contains(&player.to_string()));
    assert!(log.contains(&room_id.to_string()));
    assert!(
        !log.contains(&token[..8]),
        "disconnect log exposed credential prefix: {log}"
    );
    assert!(
        !log.contains("reconnection_token="),
        "credential field must not be logged"
    );
    assert!(server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&player, &room_id, &token)
        .await
        .is_ok());
}

// Regression #858: receiver loss before baseline submission cannot spend the retry token.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn receiver_lost_during_reconnect_baseline_build_preserves_retry_token() {
    for drop_receiver in [false, true] {
        let server = create_test_server().await;
        let mut fixture = setup_mesh_reconnect(&server, 16, 16, false).await;
        let database = server
            .database()
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .expect("in-memory database");
        database.pause_next_get_room_players_for_test();
        let reconnect_task = {
            let server = Arc::clone(&server);
            let token = fixture.token.clone();
            let current = fixture.current;
            let reconnecting = fixture.reconnecting;
            let room_id = fixture.room_id;
            tokio::spawn(async move {
                server
                    .handle_reconnect(&current, &reconnecting, &room_id, &token)
                    .await
            })
        };
        timeout(
            Duration::from_secs(1),
            database.wait_for_paused_get_room_players_for_test(),
        )
        .await
        .expect("baseline builder holds its response reservation");
        if drop_receiver {
            drop(fixture.current_rx);
        } else {
            fixture.current_rx.close();
        }
        database.release_paused_get_room_players_for_test();
        assert!(
            !timeout(Duration::from_secs(2), reconnect_task)
                .await
                .expect("reconnect completes")
                .expect("task lives"),
            "receiver loss before commit must reject restore; drop_receiver={drop_receiver}"
        );
        let manager = server.reconnection_manager().expect("reconnection enabled");
        manager
            .validate_reconnection(&fixture.reconnecting, &fixture.room_id, &fixture.token)
            .await
            .expect("old token remains valid for retry");
        assert!(!manager.has_pre_issued_token(&fixture.reconnecting).await);
        assert!(server.connection_manager.has_client(&fixture.current));
        assert!(!server.connection_manager.has_client(&fixture.reconnecting));
        assert_eq!(server.get_client_room(&fixture.current).await, None);
        assert!(!server
            .message_coordinator
            .routed_player_ids(&fixture.room_id)
            .await
            .expect("room routes")
            .expect("in-memory routing snapshot")
            .contains(&fixture.reconnecting));
        let peer_announcement = fixture.existing_rx.try_recv();
        assert!(
            matches!(peer_announcement, Err(mpsc::error::TryRecvError::Empty)),
            "a rejected restore must not announce PlayerReconnected"
        );
        assert!(!server
            .database
            .get_room_players(&fixture.room_id)
            .await
            .expect("room players")
            .iter()
            .any(|player| player.id == fixture.reconnecting));
        let (retry, mut retry_rx) = register_client(&server).await;
        server.set_client_protocol(&retry, v3_webrtc());
        assert!(
            server
                .handle_reconnect(
                    &retry,
                    &fixture.reconnecting,
                    &fixture.room_id,
                    &fixture.token
                )
                .await
        );
        match recv(&mut retry_rx).await.as_ref() {
            ServerMessage::Reconnected(payload) => {
                assert_eq!(payload.player_id, fixture.reconnecting);
                assert_ne!(
                    payload
                        .reconnection_token
                        .as_deref()
                        .expect("rotated token"),
                    fixture.token
                );
            }
            other => panic!("expected retry baseline, got {other:?}"),
        }
    }
}

// Regression #867: terminal close before baseline submission must preserve the retry token.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn socket_close_during_reconnect_baseline_build_preserves_retry_token() {
    for (classified, correlated, reason) in [false, true].into_iter().flat_map(|classified| {
        [false, true].into_iter().flat_map(move |correlated| {
            [
                crate::coordination::CloseReason::ActivityTimeout,
                crate::coordination::CloseReason::SlowConsumer,
                crate::coordination::CloseReason::Unregistered,
            ]
            .into_iter()
            .map(move |reason| (classified, correlated, reason))
        })
    }) {
        let server = create_test_server().await;
        let mut fixture = setup_mesh_reconnect(&server, 16, 16, false).await;
        let _classified_receiver = if classified {
            server.connection_manager.remove_client(&fixture.current);
            let (sender, receiver) = crate::coordination::outbound_queue::channel(16, 16);
            fixture.current = server
                .connection_manager
                .register_classified_client(
                    crate::coordination::DeliverySender::classified(sender),
                    crate::coordination::ConnectionCloseSignal::detached(),
                    next_addr(),
                    server.instance_id,
                )
                .await
                .expect("classified reconnect actor");
            server.set_client_protocol(&fixture.current, v3_webrtc());
            Some(receiver)
        } else {
            None
        };
        let operation_id = correlated.then(|| uuid::Uuid::from_u128(867));
        let database = server
            .database()
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .expect("in-memory database");
        database.pause_next_get_room_players_for_test();
        let reconnect_task = {
            let server = Arc::clone(&server);
            let token = fixture.token.clone();
            let current = fixture.current;
            let reconnecting = fixture.reconnecting;
            let room_id = fixture.room_id;
            tokio::spawn(async move {
                server
                    .handle_reconnect_operation(
                        &current,
                        &reconnecting,
                        &room_id,
                        &token,
                        operation_id,
                    )
                    .await
            })
        };
        timeout(
            Duration::from_secs(1),
            database.wait_for_paused_get_room_players_for_test(),
        )
        .await
        .expect("baseline builder holds its response reservation");
        // Capture the physical socket's signal after reassignment. The receiver
        // remains live, as it does before a paused writer observes terminal close.
        let close = server
            .connection_manager
            .close_signal_for(&fixture.reconnecting)
            .expect("reassigned socket close signal");
        assert!(close.request_close(reason));
        assert_eq!(close.requested_reason(), Some(reason));
        database.release_paused_get_room_players_for_test();
        assert!(
            !timeout(Duration::from_secs(2), reconnect_task)
                .await
                .expect("reconnect completes")
                .expect("task lives"),
            "terminal socket close before commit must reject restore; reason={reason:?}, classified={classified}, correlated={correlated}"
        );
        let manager = server.reconnection_manager().expect("reconnection enabled");
        manager
            .validate_reconnection(&fixture.reconnecting, &fixture.room_id, &fixture.token)
            .await
            .expect("old token remains valid for retry");
        assert!(!manager.has_pre_issued_token(&fixture.reconnecting).await);
        assert!(server.connection_manager.has_client(&fixture.current));
        assert!(!server.connection_manager.has_client(&fixture.reconnecting));
        assert_eq!(server.get_client_room(&fixture.current).await, None);
        assert!(!server
            .message_coordinator
            .routed_player_ids(&fixture.room_id)
            .await
            .expect("room routes")
            .expect("in-memory routing snapshot")
            .contains(&fixture.reconnecting));
        let peer_announcement = fixture.existing_rx.try_recv();
        assert!(
            matches!(peer_announcement, Err(mpsc::error::TryRecvError::Empty)),
            "a rejected restore must not announce PlayerReconnected"
        );
        assert!(!server
            .database
            .get_room_players(&fixture.room_id)
            .await
            .expect("room players")
            .iter()
            .any(|player| player.id == fixture.reconnecting));
        let (retry, mut retry_rx) = register_client(&server).await;
        server.set_client_protocol(&retry, v3_webrtc());
        assert!(
            server
                .handle_reconnect(
                    &retry,
                    &fixture.reconnecting,
                    &fixture.room_id,
                    &fixture.token
                )
                .await
        );
        match recv(&mut retry_rx).await.as_ref() {
            ServerMessage::Reconnected(payload) => {
                assert_eq!(payload.player_id, fixture.reconnecting);
                assert_ne!(
                    payload
                        .reconnection_token
                        .as_deref()
                        .expect("rotated token"),
                    fixture.token
                );
            }
            other => panic!("expected retry baseline, got {other:?}"),
        }
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn losing_unread_reconnected_baseline_requires_fresh_join_after_token_rotation() {
    let server = create_test_server().await;
    let fixture = setup_mesh_reconnect(&server, 16, 16, false).await;
    let manager = server.reconnection_manager().expect("reconnection enabled");

    assert!(
        server
            .handle_reconnect(
                &fixture.current,
                &fixture.reconnecting,
                &fixture.room_id,
                &fixture.token,
            )
            .await,
        "queue admission commits the restored identity"
    );
    assert_eq!(fixture.current_rx.len(), 1, "the baseline remains unread");
    assert!(server.connection_manager.has_client(&fixture.reconnecting));
    assert!(
        !manager
            .has_pending_reconnection(&fixture.reconnecting)
            .await
    );
    assert!(manager.has_pre_issued_token(&fixture.reconnecting).await);

    // Lose the entire queued baseline without observing its rotated token.
    // This controls queue abandonment, not a WebSocket write or network cut.
    drop(fixture.current_rx);
    server.unregister_client(&fixture.reconnecting).await;
    assert!(
        manager
            .has_pending_reconnection(&fixture.reconnecting)
            .await
    );
    assert!(!manager.has_pre_issued_token(&fixture.reconnecting).await);
    assert!(!server
        .database
        .get_room_players(&fixture.room_id)
        .await
        .expect("room membership remains readable")
        .iter()
        .any(|player| player.id == fixture.reconnecting));

    let (retry, mut retry_rx) = register_client(&server).await;
    server.set_client_protocol(&retry, v3_webrtc());
    assert!(
        !server
            .handle_reconnect(
                &retry,
                &fixture.reconnecting,
                &fixture.room_id,
                &fixture.token,
            )
            .await
    );
    assert!(matches!(
        recv(&mut retry_rx).await.as_ref(),
        ServerMessage::ReconnectionFailed { error_code, .. }
            if *error_code == ErrorCode::ReconnectionTokenInvalid
    ));
    assert!(
        manager
            .has_pending_reconnection(&fixture.reconnecting)
            .await
    );

    let room = server
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .expect("room remains readable")
        .expect("incumbent keeps the room alive");
    server
        .handle_join_room(
            &retry,
            room.game_name,
            Some(room.code),
            "reconnecting".to_string(),
            Some(2),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    assert!(matches!(
        recv(&mut retry_rx).await.as_ref(),
        ServerMessage::RoomJoined(payload)
            if payload.player_id == retry
                && payload.player_id != fixture.reconnecting
                && payload.reconnection_token.is_some()
    ));
    assert_eq!(server.get_client_room(&retry).await, Some(fixture.room_id));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_drain_flip_after_baseline_rotation_discards_the_fresh_token() {
    // Issue #707: the drain-flip window between the `Reconnected` baseline
    // builder and the commit is the one reachable post-rotation failure
    // window. The builder mints the rotated token as its last step, then the
    // commit gate re-checks the drain and refuses with `Canceled`, so the
    // reject path must discard exactly the freshly minted pre-issued token.
    // Red-proofed: removing the discard line leaves the fresh token armed
    // and fails this test on the pre-issued-token assertion.
    let server = create_test_server().await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;
    server.set_client_protocol(&existing, v3_webrtc());
    server.set_client_protocol(&current, v3_webrtc());

    let room_id = create_db_room(&server, existing).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(
            reconnecting,
            room_id,
            false,
            Some(reconnecting_info),
            server
                .connection_manager
                .game_data_epoch(&reconnecting)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    let _ = server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await;

    let database = server
        .database()
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory database");
    // Park the transaction inside the baseline builder, at its first
    // `get_room_players` read (the builder's membership read), before the
    // builder's final rotation step.
    // The admission drain pre-checks have already passed by this point, so
    // the drain flip below can only be observed at the post-builder commit
    // gate — after the token has been minted.
    database.pause_next_get_room_players_for_test();
    let reconnect_server = Arc::clone(&server);
    let retry_token = token.clone();
    let reconnect_task = tokio::spawn(async move {
        reconnect_server
            .handle_reconnect(&current, &reconnecting, &room_id, &retry_token)
            .await
    });
    timeout(
        Duration::from_secs(1),
        database.wait_for_paused_get_room_players_for_test(),
    )
    .await
    .expect("reconnect reaches the baseline builder");
    assert!(
        !server
            .reconnection_manager()
            .expect("reconnection enabled")
            .has_pre_issued_token(&reconnecting)
            .await,
        "the rotated token must not exist before the builder's final step"
    );

    assert!(
        server.begin_shutdown_drain().started_by_this_call,
        "test owns the drain window"
    );
    database.release_paused_get_room_players_for_test();
    assert!(
        !timeout(Duration::from_secs(2), reconnect_task)
            .await
            .expect("reconnect finishes")
            .expect("task lives"),
        "a post-rotation drain flip must reject the reconnect"
    );
    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { error_code, .. } => {
            assert_eq!(*error_code, ErrorCode::ServerDraining);
        }
        other => panic!("expected ReconnectionFailed(ServerDraining), got {other:?}"),
    }

    // The pin under test: the builder minted a fresh pre-issued token, and
    // the post-reassignment rejection must discard it — a player who was
    // never restored never holds an armed credential.
    assert!(
        !server
            .reconnection_manager()
            .expect("reconnection enabled")
            .has_pre_issued_token(&reconnecting)
            .await,
        "the post-rotation drain refusal must discard the freshly minted pre-issued token"
    );
    assert!(
        server.connection_manager.has_client(&current),
        "the drain refusal must restore the temporary connection id"
    );
    assert!(
        !server.connection_manager.has_client(&reconnecting),
        "the drain refusal must not leave the restored id registered"
    );
    server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&reconnecting, &room_id, &token)
        .await
        .expect("the drain refusal must release the claim for retry");
    let members = server
        .database
        .get_room_players(&room_id)
        .await
        .expect("room players");
    assert!(
        !members.iter().any(|player| player.id == reconnecting),
        "the drain refusal must roll back the restored room membership"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn failed_reconnect_rollback_does_not_leave_an_unrouted_authority() {
    let server = create_test_server_with_config(ServerConfig {
        websocket_config: WebSocketConfig {
            slow_consumer_timeout_ms: 1,
            ..WebSocketConfig::default()
        },
        ..ServerConfig::default()
    })
    .await;
    let (survivor, _survivor_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, _current_rx) = register_client_with_queue_capacity(&server, 1).await;
    let room_id = create_db_room(&server, survivor).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("seat former authority");
    server
        .database
        .update_room_authority(&room_id, Some(reconnecting))
        .await
        .expect("grant former authority");
    assert_eq!(
        server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room read")
            .expect("room exists")
            .authority_player,
        Some(reconnecting)
    );
    for player in [survivor, reconnecting] {
        server
            .connection_manager
            .assign_client_to_room(&player, room_id)
            .await;
    }
    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(reconnecting, room_id, true, Some(reconnecting_info), 1)
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove former authority");
    server.connection_manager.remove_client(&reconnecting);
    server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await
        .expect("unroute former authority");
    assert!(server
        .message_coordinator
        .try_send_to_player(&current, Arc::new(ServerMessage::Pong))
        .await
        .expect("fill response queue"));
    let db = server
        .database()
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("in-memory database");
    db.fail_remove_player_from_room_for_test(true);

    assert!(
        !server
            .handle_reconnect(&current, &reconnecting, &room_id, &token)
            .await
    );
    let room = db
        .get_room_by_id(&room_id)
        .await
        .expect("room read")
        .expect("room retained");
    assert!(
        room.players.contains_key(&reconnecting),
        "failed detach leaves row"
    );
    assert_eq!(
        room.authority_player, None,
        "an unrouted failed reconnector cannot hold authority"
    );
    server
        .reconnection_manager()
        .expect("reconnection enabled")
        .validate_reconnection(&reconnecting, &room_id, &token)
        .await
        .expect("failed restore releases claim");
    assert!(server
        .database
        .request_room_authority(&room_id, &survivor, true)
        .await
        .expect("survivor can request authority")
        .granted());
    db.fail_remove_player_from_room_for_test(false);
    assert_eq!(server.cleanup_pending_durable_player_detaches().await, 1);
    assert!(!db
        .get_room_by_id(&room_id)
        .await
        .expect("room read")
        .expect("room retained")
        .players
        .contains_key(&reconnecting));
    let (replacement, mut replacement_rx) = register_client(&server).await;
    assert!(
        server
            .handle_reconnect(&replacement, &reconnecting, &room_id, &token)
            .await
    );
    assert!(matches!(
        recv(&mut replacement_rx).await.as_ref(),
        ServerMessage::Reconnected(_)
    ));
    assert_eq!(
        db.get_room_by_id(&room_id)
            .await
            .expect("room read")
            .expect("room retained")
            .authority_player,
        Some(survivor),
        "repair and retry cannot revoke the live successor"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_from_roomed_temporary_connection_is_rejected_without_ghost_membership() {
    let server = create_test_server().await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current, mut current_rx) = register_client(&server).await;

    let target_room_id = create_db_room(&server, existing).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&target_room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, target_room_id)
        .await;

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(
            reconnecting,
            target_room_id,
            false,
            Some(reconnecting_info),
            // Mirror production: pass the real pre-disconnect incarnation epoch
            // (non-zero after the room assignment above), not 0.
            server
                .connection_manager
                .game_data_epoch(&reconnecting)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&target_room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    let _ = server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await;

    let current_room_id = create_db_room(&server, current).await;
    server
        .connection_manager
        .assign_client_to_room(&current, current_room_id)
        .await;

    let reconnected = server
        .handle_reconnect(&current, &reconnecting, &target_room_id, &token)
        .await;
    assert!(
        !reconnected,
        "reconnect from an already-roomed temporary client must fail"
    );

    match recv(&mut current_rx).await.as_ref() {
        ServerMessage::ReconnectionFailed { error_code, .. } => {
            assert_eq!(*error_code, ErrorCode::ReconnectionFailed);
        }
        other => panic!("expected ReconnectionFailed, got {other:?}"),
    }

    let current_room_members = server
        .database
        .get_room_players(&current_room_id)
        .await
        .expect("current room players");
    assert!(
        current_room_members
            .iter()
            .any(|player| player.id == current),
        "failed reconnect must not orphan the temporary player's existing room membership"
    );
    assert!(
        server.connection_manager.has_client(&current),
        "failed reconnect must leave the temporary connection registered"
    );
    assert!(
        !server.connection_manager.has_client(&reconnecting),
        "failed reconnect must not claim the disconnected player's id"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn concurrent_reconnect_attempts_with_same_token_allow_exactly_one_winner() {
    let server = create_test_server().await;
    let (existing, _existing_rx) = register_client(&server).await;
    let (reconnecting, _old_rx) = register_client(&server).await;
    let (current_a, _current_a_rx) = register_client(&server).await;
    let (current_b, _current_b_rx) = register_client(&server).await;

    let room_id = create_db_room(&server, existing).await;
    let reconnecting_info = player_info(reconnecting, "reconnecting");
    server
        .database
        .add_player_to_room(&room_id, reconnecting_info.clone())
        .await
        .expect("add reconnecting player");
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room_id)
        .await;

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(
            reconnecting,
            room_id,
            false,
            Some(reconnecting_info),
            // Mirror production: capture the connection's real pre-disconnect
            // incarnation epoch (non-zero once it has joined a room), so the
            // reconnect resumes at `epoch + 1` instead of colliding at 1.
            server
                .connection_manager
                .game_data_epoch(&reconnecting)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &reconnecting)
        .await
        .expect("remove reconnecting player");
    server.connection_manager.remove_client(&reconnecting);
    let _ = server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await;

    let server_a = Arc::clone(&server);
    let server_b = Arc::clone(&server);
    let token_a = token.clone();
    let token_b = token.clone();
    let reconnect_a = async move {
        server_a
            .handle_reconnect(&current_a, &reconnecting, &room_id, &token_a)
            .await
    };
    let reconnect_b = async move {
        server_b
            .handle_reconnect(&current_b, &reconnecting, &room_id, &token_b)
            .await
    };

    let (success_a, success_b) = tokio::join!(reconnect_a, reconnect_b);
    let success_count = [success_a, success_b]
        .into_iter()
        .filter(|success| *success)
        .count();
    assert_eq!(
        success_count, 1,
        "exactly one concurrent reconnect may claim a single-use token"
    );
    assert!(
        server.connection_manager.has_client(&reconnecting),
        "the winning reconnect should own the restored player id"
    );
    let remaining_temporary_connections = [current_a, current_b]
        .into_iter()
        .filter(|player_id| server.connection_manager.has_client(player_id))
        .count();
    assert_eq!(
        remaining_temporary_connections, 1,
        "the losing fresh connection should remain temporary; the winner should be reassigned"
    );

    let members = server
        .database
        .get_room_players(&room_id)
        .await
        .expect("room players");
    assert_eq!(
        members
            .iter()
            .filter(|player| player.id == reconnecting)
            .count(),
        1,
        "same-token concurrent reconnects must not duplicate room membership"
    );
}

// ---------------------------------------------------------------------------
// signals_relayed metric (P5).
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn handle_signal_increments_signals_relayed_on_accepted_dispatch() {
    let server = create_test_server().await;
    let (alice, _alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&bob, room_id)
        .await;

    assert_eq!(
        server.metrics.signals_relayed.load(Ordering::Relaxed),
        0,
        "no signals relayed before any handle_signal call"
    );

    server
        .handle_signal(&alice, bob, json!({ "Offer": "x" }))
        .await;

    // Sanity: the best-effort dispatch reached this receiver in the available-channel case.
    match recv(&mut bob_rx).await.as_ref() {
        ServerMessage::Signal { from, .. } => assert_eq!(*from, alice),
        other => panic!("expected Signal, got {other:?}"),
    }
    assert_eq!(
        server.metrics.signals_relayed.load(Ordering::Relaxed),
        1,
        "an accepted dispatch must increment signals_relayed exactly once"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn handle_signal_counts_valid_dispatch_when_receiver_is_closed() {
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&bob, room_id)
        .await;

    drop(bob_rx);

    server
        .handle_signal(&alice, bob, json!({ "Offer": "x" }))
        .await;

    assert_eq!(
        error_code(recv(&mut alice_rx).await.as_ref()),
        Some(ErrorCode::SignalTargetNotFound)
    );
    assert_silent(&mut alice_rx).await;
    assert_eq!(
        server.metrics.signals_relayed.load(Ordering::Relaxed),
        1,
        "signals_relayed counts accepted best-effort dispatch, not receiver delivery"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn handle_signal_does_not_count_rejected_cross_room_signal() {
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    // Alice and Bob are in DIFFERENT rooms => cross-room signal is rejected.
    server
        .connection_manager
        .assign_client_to_room(&alice, uuid::Uuid::new_v4())
        .await;
    server
        .connection_manager
        .assign_client_to_room(&bob, uuid::Uuid::new_v4())
        .await;

    server
        .handle_signal(&alice, bob, json!({ "Offer": "x" }))
        .await;

    // Alice gets a rejection error; Bob never receives the signal.
    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::CrossRoomSignal));
    assert_silent(&mut bob_rx).await;

    assert_eq!(
        server.metrics.signals_relayed.load(Ordering::Relaxed),
        0,
        "a rejected cross-room signal must NOT count as relayed"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn handle_signal_does_not_count_rate_limited_signal() {
    // A 0-budget signal limiter rejects every relay attempt; none may count.
    let server = create_test_server_with_signals(0).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&bob, room_id)
        .await;

    server
        .handle_signal(&alice, bob, json!({ "Offer": "x" }))
        .await;

    let msg = recv(&mut alice_rx).await;
    assert_eq!(error_code(&msg), Some(ErrorCode::SignalRateLimited));
    assert_silent(&mut bob_rx).await;
    assert_eq!(
        server.metrics.signals_relayed.load(Ordering::Relaxed),
        0,
        "a rate-limited signal must NOT count as relayed"
    );
}

// ---------------------------------------------------------------------------
// TransportStatus handler (P5): per-connection state + p2p/relay metrics, v3 gating.
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_webrtc_connected_records_p2p_and_state() {
    let server = create_test_server().await;
    let (alice, _alice_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());

    server
        .handle_client_message(
            &alice,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: true,
            },
        )
        .await;

    assert_eq!(
        server.client_transport_status(&alice),
        Some((Transport::WebRtc, true)),
        "the per-connection transport status must be recorded"
    );
    assert_eq!(
        server.metrics.p2p_established.load(Ordering::Relaxed),
        1,
        "webrtc + connected must record one p2p_established"
    );
    assert_eq!(
        server.metrics.relay_fallback.load(Ordering::Relaxed),
        0,
        "a connected p2p report must not count as relay_fallback"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_direct_connected_records_p2p() {
    let server = create_test_server().await;
    let (alice, _alice_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc_direct_host());

    server
        .handle_client_message(
            &alice,
            ClientMessage::TransportStatus {
                transport: Transport::Direct,
                connected: true,
            },
        )
        .await;

    assert_eq!(
        server.client_transport_status(&alice),
        Some((Transport::Direct, true))
    );
    assert_eq!(
        server.metrics.p2p_established.load(Ordering::Relaxed),
        1,
        "direct + connected is a P2P establishment"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_disconnected_records_relay_fallback() {
    let server = create_test_server().await;
    let (alice, _alice_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());

    server
        .handle_client_message(
            &alice,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: false,
            },
        )
        .await;

    assert_eq!(
        server.client_transport_status(&alice),
        Some((Transport::WebRtc, false))
    );
    assert_eq!(
        server.metrics.relay_fallback.load(Ordering::Relaxed),
        1,
        "connected=false must record one relay_fallback"
    );
    assert_eq!(
        server.metrics.p2p_established.load(Ordering::Relaxed),
        0,
        "a fallback report must not count as p2p_established"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_relay_connected_moves_no_counter_but_records_state() {
    // `connected: true` with `transport: relay` means "still on the floor": it is
    // neither a P2P establishment nor a fallback, so it moves no metric — only the
    // per-connection state is updated.
    let server = create_test_server().await;
    let (alice, _alice_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());

    server
        .handle_client_message(
            &alice,
            ClientMessage::TransportStatus {
                transport: Transport::Relay,
                connected: true,
            },
        )
        .await;

    assert_eq!(
        server.client_transport_status(&alice),
        Some((Transport::Relay, true)),
        "the report is still recorded as per-connection state"
    );
    assert_eq!(
        server.metrics.p2p_established.load(Ordering::Relaxed),
        0,
        "relay + connected is not a P2P establishment"
    );
    assert_eq!(
        server.metrics.relay_fallback.load(Ordering::Relaxed),
        0,
        "relay + connected is not a fallback event"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_from_non_v3_client_is_ignored() {
    // A v2 client can never legitimately send TransportStatus; the report must be
    // dropped — no per-connection state, no metric movement (defense-in-depth).
    let server = create_test_server().await;
    let (legacy, mut legacy_rx) = register_client(&server).await;
    server.set_client_protocol(&legacy, v2_with_webrtc_transport());

    server
        .handle_client_message(
            &legacy,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: true,
            },
        )
        .await;

    // The ignored report must also leak no message back to the v2 client.
    assert_silent(&mut legacy_rx).await;

    assert_eq!(
        server.client_transport_status(&legacy),
        None,
        "a non-v3 client's TransportStatus must NOT update per-connection state"
    );
    assert_eq!(
        server.metrics.p2p_established.load(Ordering::Relaxed),
        0,
        "a non-v3 client's TransportStatus must not move p2p_established"
    );
    assert_eq!(
        server.metrics.relay_fallback.load(Ordering::Relaxed),
        0,
        "a non-v3 client's TransportStatus must not move relay_fallback"
    );
}

// ---------------------------------------------------------------------------
// PeerTransportStatus fan-out (P5 refinement): an accepted TransportStatus
// state change is fanned out to the sender's current room — v3 recipients only,
// sender excluded, duplicates never re-fan-out, no room ⇒ no fan-out.
// ---------------------------------------------------------------------------

/// Assert the next message is `PeerTransportStatus` with the given contents.
async fn expect_peer_transport_status(
    receiver: &mut mpsc::Receiver<Arc<ServerMessage>>,
    expected_peer: PlayerId,
    expected_transport: Transport,
    expected_connected: bool,
) {
    match recv(receiver).await.as_ref() {
        ServerMessage::PeerTransportStatus {
            peer_id,
            transport,
            connected,
        } => {
            assert_eq!(*peer_id, expected_peer, "fan-out must name the reporter");
            assert_eq!(*transport, expected_transport);
            assert_eq!(*connected, expected_connected);
        }
        other => panic!("expected PeerTransportStatus, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_change_fans_out_to_v3_room_peers_only() {
    // Alice (v3 + webrtc) reports a state change in a room with Bob (v3
    // RELAY-ONLY — must still receive: the fan-out is deliberately NOT gated on
    // the recipient's transport capabilities, unlike the session predicate) and
    // Carol (v2 — must NEVER receive a v3-only message). The
    // reporter itself hears nothing.
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    let (carol, mut carol_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_relay_only());
    server.set_client_protocol(&carol, v2_with_webrtc_transport());

    let room_id = create_db_room(&server, alice).await;
    for (id, name) in [(bob, "bob"), (carol, "carol")] {
        server
            .database
            .add_player_to_room(&room_id, player_info(id, name))
            .await
            .expect("add member");
    }
    for id in [alice, bob, carol] {
        server
            .connection_manager
            .assign_client_to_room(&id, room_id)
            .await;
    }

    server
        .handle_client_message(
            &alice,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: true,
            },
        )
        .await;

    expect_peer_transport_status(&mut bob_rx, alice, Transport::WebRtc, true).await;
    assert_silent(&mut bob_rx).await;
    // The v2 member observes nothing, and the sender is excluded.
    assert_silent(&mut carol_rx).await;
    assert_silent(&mut alice_rx).await;
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        1,
        "one fan-out EVENT (not per recipient)"
    );
}

/// #826: read-only reports still wait for an admitted room mutation.
#[tokio::test(start_paused = true)]
async fn transport_report_snapshot_waits_for_room_mutation_after_caller_cancellation() {
    let server = create_test_server().await;
    let (reporter, mut reporter_rx) = register_client(&server).await;
    let (observer, mut observer_rx) = register_client(&server).await;
    for player in [reporter, observer] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    let room = create_db_room(&server, reporter).await;
    assert!(server
        .database
        .add_player_to_room(&room, player_info(observer, "Observer"))
        .await
        .unwrap());
    for player in [reporter, observer] {
        server
            .connection_manager
            .assign_client_to_room(&player, room)
            .await;
    }
    let mutation = server
        .message_coordinator
        .lock_room_event_mutation(&room)
        .await;
    let report_server = server.clone();
    let caller = tokio::spawn(async move {
        report_server
            .handle_client_message(
                &reporter,
                ClientMessage::TransportStatus {
                    transport: Transport::WebRtc,
                    connected: false,
                },
            )
            .await;
    });
    timeout(Duration::from_secs(1), async {
        while server.metrics.relay_fallback.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("report accepts its state before room admission");
    tokio::task::yield_now().await;
    assert!(
        !caller.is_finished(),
        "the report snapshot must wait for room mutation"
    );
    let pending = observer_rx.try_recv();
    assert!(matches!(pending, Err(mpsc::error::TryRecvError::Empty)));
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    drop(mutation);
    expect_peer_transport_status(&mut observer_rx, reporter, Transport::WebRtc, false).await;
    for receiver in [&mut reporter_rx, &mut observer_rx] {
        let pending = receiver.try_recv();
        assert!(matches!(pending, Err(mpsc::error::TryRecvError::Empty)));
    }
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        1
    );
}

async fn assert_transport_status_slow_peers_share_one_timeout_window(slow_peer_count: u8) {
    let server = create_test_server_with_config(ServerConfig {
        websocket_config: WebSocketConfig {
            slow_consumer_timeout_ms: 5_000,
            ..WebSocketConfig::default()
        },
        ..ServerConfig::default()
    })
    .await;
    let (reporter, _reporter_rx) = register_client(&server).await;
    server.set_client_protocol(&reporter, v3_webrtc());
    let room_id = create_db_room_with_max(&server, reporter, slow_peer_count + 1).await;
    server
        .connection_manager
        .assign_client_to_room(&reporter, room_id)
        .await;
    let mut slow_receivers = Vec::new();
    for index in 0..slow_peer_count {
        let (player, receiver) = register_client_with_queue_capacity(&server, 1).await;
        slow_receivers.push(receiver);
        server.set_client_protocol(&player, v3_webrtc());
        assert!(server
            .database
            .add_player_to_room(&room_id, player_info(player, &format!("slow-{index}")))
            .await
            .unwrap());
        server
            .connection_manager
            .assign_client_to_room(&player, room_id)
            .await;
        server
            .message_coordinator
            .send_to_player(&player, Arc::new(ServerMessage::Pong))
            .await
            .unwrap();
    }

    let fanout = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server
                .handle_client_message(
                    &reporter,
                    ClientMessage::TransportStatus {
                        transport: Transport::WebRtc,
                        connected: true,
                    },
                )
                .await;
        })
    };
    for _ in 0..10_000 {
        if server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == u64::from(slow_peer_count)
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed),
        u64::from(slow_peer_count)
    );
    tokio::time::advance(Duration::from_millis(4_999)).await;
    assert_eq!(
        server
            .metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0
    );
    tokio::time::advance(Duration::from_millis(1)).await;
    for _ in 0..10_000 {
        if server
            .metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed)
            == u64::from(slow_peer_count)
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        server
            .metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        u64::from(slow_peer_count),
        "all fan-out waits expire in the same timeout window"
    );
    fanout.await.expect("fan-out task must not panic");
}

#[tokio::test(start_paused = true)]
async fn transport_status_slow_peers_share_one_timeout_window() {
    for recipients in 1..=3 {
        assert_transport_status_slow_peers_share_one_timeout_window(recipients).await;
    }
}

#[tokio::test(start_paused = true)]
async fn transport_status_slow_peers_across_groups_share_one_timeout_window() {
    assert_transport_status_slow_peers_share_one_timeout_window(33).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn duplicate_transport_status_does_not_refan_out() {
    let server = create_test_server().await;
    let (alice, _alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = create_db_room(&server, alice).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(bob, "bob"))
        .await
        .expect("add bob");
    for id in [alice, bob] {
        server
            .connection_manager
            .assign_client_to_room(&id, room_id)
            .await;
    }

    let report = ClientMessage::TransportStatus {
        transport: Transport::WebRtc,
        connected: true,
    };
    // First report IS a state change and fans out…
    server.handle_client_message(&alice, report.clone()).await;
    expect_peer_transport_status(&mut bob_rx, alice, Transport::WebRtc, true).await;

    // …the byte-identical duplicate is dropped at the dedup gate: no fan-out,
    // no counter movement.
    server.handle_client_message(&alice, report).await;
    assert_silent(&mut bob_rx).await;
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        1,
        "a duplicate report must not re-fan-out"
    );
    assert_eq!(
        server.metrics.p2p_established.load(Ordering::Relaxed),
        1,
        "the duplicate must not inflate p2p_established either"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_flap_fans_out_each_transition() {
    // true ⇒ false ⇒ true: every report is a real transition, so the peer sees
    // all three states in order (eventually-consistent peer view of a flapping
    // data path).
    let server = create_test_server().await;
    let (alice, _alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = create_db_room(&server, alice).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(bob, "bob"))
        .await
        .expect("add bob");
    for id in [alice, bob] {
        server
            .connection_manager
            .assign_client_to_room(&id, room_id)
            .await;
    }

    for connected in [true, false, true] {
        server
            .handle_client_message(
                &alice,
                ClientMessage::TransportStatus {
                    transport: Transport::WebRtc,
                    connected,
                },
            )
            .await;
    }

    expect_peer_transport_status(&mut bob_rx, alice, Transport::WebRtc, true).await;
    expect_peer_transport_status(&mut bob_rx, alice, Transport::WebRtc, false).await;
    expect_peer_transport_status(&mut bob_rx, alice, Transport::WebRtc, true).await;
    assert_silent(&mut bob_rx).await;
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        3,
        "each real transition is one fan-out event"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_fanout_is_bounded_by_signal_budget() {
    // `TransportStatus` is v3 WebRTC control-plane traffic, and an accepted state
    // change triggers a 1→N `PeerTransportStatus` fan-out to the room. A client
    // that alternates `connected` to force a `Changed` on every frame (defeating
    // the dedup gate) must not be able to use the tiny message as an unbounded
    // room amplifier: the accepted-change path consumes the same per-connection
    // budget as `Signal` (`max_signals`). Over-budget changes are dropped
    // SILENTLY (no error frame — `TransportStatus` is informational), but the
    // per-connection state is still recorded. Budget = 2 here.
    let server = create_test_server_with_signals(2).await;
    let (alice, _alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = create_db_room(&server, alice).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(bob, "bob"))
        .await
        .expect("add bob");
    for id in [alice, bob] {
        server
            .connection_manager
            .assign_client_to_room(&id, room_id)
            .await;
    }

    // Five real transitions, but only two fit the budget.
    for connected in [true, false, true, false, true] {
        server
            .handle_client_message(
                &alice,
                ClientMessage::TransportStatus {
                    transport: Transport::WebRtc,
                    connected,
                },
            )
            .await;
    }

    // Bob sees exactly the two budgeted transitions, in order, then nothing.
    expect_peer_transport_status(&mut bob_rx, alice, Transport::WebRtc, true).await;
    expect_peer_transport_status(&mut bob_rx, alice, Transport::WebRtc, false).await;
    assert_silent(&mut bob_rx).await;
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        2,
        "fan-out events are capped at the per-connection control-plane budget"
    );
    // Only the 1→N fan-out is budget-bounded. The O(1) local bookkeeping is NOT:
    // every accepted transition still updates the per-connection state and the
    // p2p/relay observability counters, so the budget cannot distort metrics.
    // The five transitions are [true, false, true, false, true] over WebRtc:
    // three `true` ⇒ p2p_established += 3, two `false` ⇒ relay_fallback += 2.
    assert_eq!(
        server.metrics.p2p_established.load(Ordering::Relaxed),
        3,
        "every accepted P2P-up transition is counted, even when its fan-out is dropped"
    );
    assert_eq!(
        server.metrics.relay_fallback.load(Ordering::Relaxed),
        2,
        "every accepted fallback transition is counted, even when its fan-out is dropped"
    );
    // The latest reported state is still recorded even though its fan-out was
    // dropped (per-connection truth is never rate-limited).
    assert_eq!(
        server.client_transport_status(&alice),
        Some((Transport::WebRtc, true)),
        "the connection's own transport state tracks the last report regardless of fan-out budget"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn over_budget_transport_status_does_not_load_room_members() {
    // Once the sender is already over the fan-out budget, the handler should
    // drop the informational peer notice before taking the fallible/O(room)
    // membership snapshot. The local state/metrics still update because they
    // are O(1) bookkeeping, not fan-out work.
    let server = create_test_server_with_signals(1).await;
    let (alice, _alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = create_db_room(&server, alice).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(bob, "bob"))
        .await
        .expect("add bob");
    for id in [alice, bob] {
        server
            .connection_manager
            .assign_client_to_room(&id, room_id)
            .await;
    }

    server
        .handle_client_message(
            &alice,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: true,
            },
        )
        .await;
    expect_peer_transport_status(&mut bob_rx, alice, Transport::WebRtc, true).await;
    assert_eq!(valid_signal_budget_used(&server, &alice).await, 1);

    let db = server
        .database()
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory database");
    let member_lookups_after_budgeted_fanout = db.get_room_players_calls_for_test();
    db.fail_get_room_players_for_test(true);

    server
        .handle_client_message(
            &alice,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: false,
            },
        )
        .await;

    assert_silent(&mut bob_rx).await;
    assert_eq!(
        db.get_room_players_calls_for_test(),
        member_lookups_after_budgeted_fanout,
        "over-budget fan-out must be dropped before loading room members"
    );
    assert_eq!(
        valid_signal_budget_used(&server, &alice).await,
        1,
        "over-budget preflight must not consume an additional slot"
    );
    assert_eq!(
        server.client_transport_status(&alice),
        Some((Transport::WebRtc, false)),
        "local transport truth still tracks the over-budget report"
    );
    assert_eq!(
        server.metrics.relay_fallback.load(Ordering::Relaxed),
        1,
        "over-budget reports still update O(1) observability"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_without_room_records_state_but_fans_out_nothing() {
    // A room-less reporter still gets its per-connection state recorded (the
    // pre-fan-out behavior is preserved), but there is no room to notify.
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    // Bob sits in a room alice is NOT in — he must hear nothing.
    let room_id = create_db_room(&server, bob).await;
    server
        .connection_manager
        .assign_client_to_room(&bob, room_id)
        .await;

    server
        .handle_client_message(
            &alice,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: true,
            },
        )
        .await;

    assert_eq!(
        server.client_transport_status(&alice),
        Some((Transport::WebRtc, true)),
        "the state is still recorded for a room-less reporter"
    );
    assert_silent(&mut bob_rx).await;
    assert_silent(&mut alice_rx).await;
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        0,
        "no room ⇒ no fan-out event"
    );
    assert_eq!(
        server.metrics.p2p_established.load(Ordering::Relaxed),
        1,
        "the accepted report still moves p2p_established"
    );
    // The fan-out rate-limit gate sits AFTER the no-room early return, so a
    // room-less reporter spends no signal budget on a fan-out that can't happen.
    assert_eq!(
        valid_signal_budget_used(&server, &alice).await,
        0,
        "a room-less TransportStatus must not consume the sender's signal budget"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_uses_exact_routing_when_database_lookup_fails() {
    // Production owns an exact coordinator routing snapshot, so informational
    // fan-out neither needs nor consults the fallible database membership path.
    // This keeps a transient storage outage from suppressing live control
    // traffic while preserving the same per-sender fan-out budget.
    let server = create_test_server_with_signals(1).await;
    let (alice, _alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = create_db_room(&server, alice).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(bob, "bob"))
        .await
        .expect("add bob");
    for id in [alice, bob] {
        server
            .connection_manager
            .assign_client_to_room(&id, room_id)
            .await;
    }

    let db = server
        .database()
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory database");
    db.fail_get_room_players_for_test(true);

    server
        .handle_client_message(
            &alice,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: true,
            },
        )
        .await;

    expect_peer_transport_status(&mut bob_rx, alice, Transport::WebRtc, true).await;
    assert_eq!(
        valid_signal_budget_used(&server, &alice).await,
        1,
        "the routed fan-out consumes the one valid-signal budget slot"
    );
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        1,
        "exact routing makes this a successful fan-out event"
    );
    assert_eq!(
        server.client_transport_status(&alice),
        Some((Transport::WebRtc, true)),
        "the local transport state is recorded with the routed fan-out"
    );

    db.fail_get_room_players_for_test(false);
    server
        .handle_client_message(
            &alice,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: false,
            },
        )
        .await;

    assert_silent(&mut bob_rx).await;
    assert_eq!(
        valid_signal_budget_used(&server, &alice).await,
        1,
        "the over-budget transition cannot consume another slot"
    );
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        1,
        "only the first routed fan-out is counted"
    );
    assert_eq!(
        server.client_transport_status(&alice),
        Some((Transport::WebRtc, false)),
        "over-budget fan-out still records the sender's latest local state"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_sender_only_room_does_not_consume_signal_budget() {
    let server = create_test_server().await;
    let (alice, mut alice_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());

    let room_id = create_db_room(&server, alice).await;
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;

    server
        .handle_client_message(
            &alice,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: true,
            },
        )
        .await;

    assert_silent(&mut alice_rx).await;
    assert_eq!(
        valid_signal_budget_used(&server, &alice).await,
        0,
        "a sender-only room has no fan-out recipients to charge for"
    );
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        0,
        "a sender-only room is not a fan-out event"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_room_with_only_v2_peers_does_not_consume_signal_budget() {
    let server = create_test_server().await;
    let (alice, _alice_rx) = register_client(&server).await;
    let (legacy, mut legacy_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&legacy, v2_with_webrtc_transport());

    let room_id = create_db_room(&server, alice).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(legacy, "legacy"))
        .await
        .expect("add legacy peer");
    for id in [alice, legacy] {
        server
            .connection_manager
            .assign_client_to_room(&id, room_id)
            .await;
    }

    server
        .handle_client_message(
            &alice,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: true,
            },
        )
        .await;

    assert_silent(&mut legacy_rx).await;
    assert_eq!(
        valid_signal_budget_used(&server, &alice).await,
        0,
        "legacy-only recipient sets must not consume v3 control-plane budget"
    );
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        0,
        "no eligible v3 recipients means no fan-out event"
    );
}

// ---------------------------------------------------------------------------
// Relay floor never closes (P5): GameData still relays after a P2P-failure report.
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn game_data_still_relays_after_transport_status_disconnected() {
    let server = create_test_server().await;
    let (alice, _alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    server
        .connection_manager
        .assign_client_to_room(&alice, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&bob, room_id)
        .await;

    // Alice reports her P2P path failed and she fell back to the relay floor.
    server
        .handle_client_message(
            &alice,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: false,
            },
        )
        .await;

    expect_peer_transport_status(&mut bob_rx, alice, Transport::WebRtc, false).await;

    // The server keeps relaying GameData unconditionally — the floor never closes.
    let payload = json!({ "tick": 42 });
    server
        .handle_game_data(&alice, payload.clone(), None, None)
        .await;

    match recv(&mut bob_rx).await.as_ref() {
        ServerMessage::GameData {
            from_player, data, ..
        } => {
            assert_eq!(*from_player, alice);
            assert_eq!(*data, payload);
        }
        other => panic!("expected relayed GameData after fallback, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn refreshed_finalized_plans_carry_no_phantom_authority_after_departure() {
    // Issue #447: when a mid-game authority departs, storage clears the
    // designation and every member's `is_authority` flag, and the session
    // refresh for a later finalized join must reflect that: no refreshed plan
    // may name the departed authority as a peer or mark any peer as authority.
    let server = create_test_server_with_session(mesh_session_config()).await;
    let (authority, mut authority_rx) = register_client(&server).await;
    let (incumbent, mut incumbent_rx) = register_client(&server).await;
    let (joiner, mut joiner_rx) = register_client(&server).await;
    for id in [&authority, &incumbent, &joiner] {
        server.set_client_protocol(id, v3_webrtc());
    }

    let room_id = create_db_room_with_max(&server, authority, 3).await;
    server
        .database
        .add_player_to_room(&room_id, player_info(incumbent, "incumbent"))
        .await
        .expect("add incumbent");
    server
        .database
        .add_player_to_room(&room_id, player_info(joiner, "joiner"))
        .await
        .expect("add finalized joiner");
    for player_id in [&authority, &incumbent, &joiner] {
        server
            .connection_manager
            .assign_client_to_room(player_id, room_id)
            .await;
    }
    finalize_db_room(&server, &room_id, &[authority, incumbent, joiner]).await;
    store_active_plan(&server, room_id, Topology::Mesh, Transport::WebRtc, None);

    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("finalized room lookup")
        .expect("finalized room remains present");
    assert_eq!(
        room.authority_player,
        Some(authority),
        "fixture premise: the room has a designated authority"
    );
    let stamp = server
        .connection_manager
        .current_relay_stamp_in_room(&joiner, &room_id)
        .expect("joiner has a routed incarnation");
    let mut joined_player = room
        .players
        .get(&joiner)
        .cloned()
        .expect("joiner remains in finalized snapshot");
    joined_player.epoch = Some(stamp.epoch);
    joined_player.seq = Some(stamp.seq);

    // The authority departs mid-game: storage clears the designation and
    // flags, and the departed member's route disappears.
    server
        .database
        .remove_player_from_room(&room_id, &authority)
        .await
        .expect("remove departed authority")
        .expect("authority was present");
    let departed_delivery = server
        .connection_manager
        .clear_room_assignment(&authority)
        .expect("departed authority remains connected");
    server
        .message_coordinator
        .register_local_client(authority, None, departed_delivery)
        .await
        .expect("unroute departed authority");
    let cleared_room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists");
    assert_eq!(
        cleared_room.authority_player, None,
        "the departure clears the designation"
    );
    assert!(
        cleared_room
            .players
            .values()
            .all(|player| !player.is_authority),
        "the departure clears every member's authority flag"
    );

    // The joiner's finalized publication refreshes the surviving members'
    // plans over the post-clearance membership.
    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&room_id)
        .await;
    assert!(
        server
            .publish_finalized_join_membership(
                Arc::new(room.clone()),
                joiner,
                joined_player.clone(),
                guard,
            )
            .await
    );

    for (rx, who, expected_peer) in [
        (&mut joiner_rx, "joiner", incumbent),
        (&mut incumbent_rx, "incumbent", joiner),
    ] {
        if who == "incumbent" {
            assert!(matches!(
                recv(rx).await.as_ref(),
                ServerMessage::PlayerJoined { player } if player.id == joiner
            ));
        }
        match recv(rx).await.as_ref() {
            ServerMessage::SessionPlan(plan) => {
                assert_eq!(plan.topology, Topology::Mesh);
                assert_eq!(plan.host, None, "no phantom elected host either");
                assert_eq!(
                    plan.peers.len(),
                    1,
                    "{who}'s refreshed plan still pairs the surviving member: {:?}",
                    plan.peers
                );
                assert_eq!(
                    plan.peers[0].player_id, expected_peer,
                    "{who}'s refreshed plan names exactly the surviving member"
                );
                for peer in &plan.peers {
                    assert_ne!(
                        peer.player_id, authority,
                        "{who}'s refreshed plan must not name the departed authority"
                    );
                    assert!(
                        !peer.is_authority,
                        "{who}'s refreshed plan carries a phantom authority: {:?}",
                        plan.peers
                    );
                }
            }
            other => panic!("{who} expected a refreshed SessionPlan, got {other:?}"),
        }
    }
    assert_silent(&mut authority_rx).await;
    assert_silent(&mut joiner_rx).await;
    assert_silent(&mut incumbent_rx).await;
}

#[tokio::test(start_paused = true)]
async fn reconnect_publication_preserves_validated_direct_host_endpoints() {
    for host_address in ["192.0.2.1", "0.0.0.0"] {
        let server = create_test_server_with_session(mesh_session_config()).await;
        let mut fixture = setup_mesh_reconnect(&server, 16, 16, true).await;
        server.set_client_protocol(&fixture.existing, v3_webrtc_direct_host());
        server.set_client_protocol(&fixture.current, v3_webrtc_direct_host());
        store_active_plan(
            &server,
            fixture.room_id,
            Topology::Host,
            Transport::Direct,
            Some(fixture.existing),
        );
        assert!(server
            .database
            .update_player_connection_info(
                &fixture.room_id,
                &fixture.existing,
                ConnectionInfo::Direct {
                    host: host_address.into(),
                    port: 7777
                }
            )
            .await
            .unwrap());
        assert!(
            server
                .handle_reconnect(
                    &fixture.current,
                    &fixture.reconnecting,
                    &fixture.room_id,
                    &fixture.token
                )
                .await
        );
        assert!(
            matches!(recv(&mut fixture.current_rx).await.as_ref(), ServerMessage::Reconnected(payload)
            if payload.player_id == fixture.reconnecting && payload.current_players.len() == 2)
        );
        let actor_plan = recv(&mut fixture.current_rx).await;
        let ServerMessage::SessionPlan(actor_plan) = actor_plan.as_ref() else {
            panic!("{actor_plan:?}");
        };
        let lifecycle = recv(&mut fixture.existing_rx).await;
        assert!(
            matches!(lifecycle.as_ref(), ServerMessage::PlayerReconnected {player_id, player: Some(player), ..}
            if *player_id == fixture.reconnecting && player.id == fixture.reconnecting && player.name == "reconnecting")
        );
        let host_plan = recv(&mut fixture.existing_rx).await;
        let ServerMessage::SessionPlan(host_plan) = host_plan.as_ref() else {
            panic!("{host_plan:?}");
        };
        assert_eq!(host_plan.generation, actor_plan.generation);
        for (recipient, plan) in [
            (fixture.reconnecting, actor_plan),
            (fixture.existing, host_plan),
        ] {
            assert_eq!(plan.fallback, Transport::Relay);
            assert!(plan.ice_servers.is_empty());
            if host_address == "192.0.2.1" {
                assert_eq!(plan.topology, Topology::Host);
                assert_eq!(plan.transport, Transport::Direct);
                assert_eq!(plan.host, Some(fixture.existing));
                assert_eq!(
                    plan.direct_endpoint,
                    Some(crate::protocol::DirectEndpoint {
                        host: host_address.into(),
                        port: 7777
                    })
                );
                assert_eq!(plan.peers.len(), 1);
                assert_eq!(
                    plan.peers[0].player_id,
                    if recipient == fixture.existing {
                        fixture.reconnecting
                    } else {
                        fixture.existing
                    }
                );
                assert_eq!(plan.peers[0].initiate, recipient != fixture.existing);
            } else {
                assert_eq!(plan.topology, Topology::Relay);
                assert_eq!(plan.transport, Transport::Relay);
                assert_eq!(plan.host, None);
                assert_eq!(plan.direct_endpoint, None);
                assert!(plan.peers.is_empty());
            }
        }
        assert_silent(&mut fixture.current_rx).await;
        assert_silent(&mut fixture.existing_rx).await;
        let stored = server
            .database
            .get_room_player_snapshot(&fixture.room_id, &fixture.existing)
            .await
            .unwrap()
            .unwrap()
            .player
            .unwrap();
        assert!(
            matches!(stored.connection_info.as_deref(), Some(ConnectionInfo::Direct {host, port}) if *host == host_address && *port == 7777)
        );
    }
}

/// #1390: retries must reread capabilities after the first decision was built.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_routing_retry_applies_changed_survivor_capabilities() {
    for downgrade in [false, true] {
        let server = create_test_server_with_config(ServerConfig {
            websocket_config: WebSocketConfig {
                slow_consumer_timeout_ms: 10,
                ..WebSocketConfig::default()
            },
            ..ServerConfig::default()
        })
        .await;
        let mut fixture = setup_mesh_reconnect_with_ready(&server, 1, 16, true, false, 3).await;
        let (survivor, mut survivor_rx) = register_client(&server).await;
        server.set_client_protocol(&survivor, v3_webrtc());
        assert!(server
            .database
            .add_player_to_room(&fixture.room_id, player_info(survivor, "survivor"))
            .await
            .unwrap());
        server
            .connection_manager
            .assign_client_to_room(&survivor, fixture.room_id)
            .await;
        assert!(server
            .message_coordinator
            .try_send_to_player(&fixture.existing, Arc::new(ServerMessage::Pong))
            .await
            .unwrap());
        let reconnect = {
            let server = Arc::clone(&server);
            let current = fixture.current;
            let reconnecting = fixture.reconnecting;
            let room_id = fixture.room_id;
            let token = fixture.token.clone();
            tokio::spawn(async move {
                server
                    .handle_reconnect(&current, &reconnecting, &room_id, &token)
                    .await
            })
        };
        timeout(Duration::from_secs(1), async {
            while server
                .metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed)
                == 0
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the first decision must wait for the slow incumbent");
        assert!(!reconnect.is_finished());
        if downgrade {
            server.set_client_protocol(&survivor, v3_relay_only());
        }
        assert!(timeout(Duration::from_secs(1), reconnect)
            .await
            .unwrap()
            .unwrap());
        let baseline = recv(&mut fixture.current_rx).await;
        assert!(
            matches!(baseline.as_ref(), ServerMessage::Reconnected(payload)
            if payload.player_id == fixture.reconnecting && payload.current_players.len() == 3)
        );
        let actor_plan = recv(&mut fixture.current_rx).await;
        let ServerMessage::SessionPlan(actor_plan) = actor_plan.as_ref() else {
            panic!("{actor_plan:?}");
        };
        let lifecycle = recv(&mut survivor_rx).await;
        assert!(
            matches!(lifecycle.as_ref(), ServerMessage::PlayerReconnected {player_id, player: Some(player), ..}
            if *player_id == fixture.reconnecting && player.id == fixture.reconnecting)
        );
        let survivor_plan = recv(&mut survivor_rx).await;
        let ServerMessage::SessionPlan(survivor_plan) = survivor_plan.as_ref() else {
            panic!("{survivor_plan:?}");
        };
        assert_eq!(actor_plan.generation, survivor_plan.generation);
        for (recipient, plan) in [
            (fixture.reconnecting, actor_plan),
            (survivor, survivor_plan),
        ] {
            assert_eq!(plan.topology, Topology::Mesh);
            assert_eq!(plan.transport, Transport::WebRtc);
            assert_eq!(plan.fallback, Transport::Relay);
            assert_eq!(plan.host, None);
            assert_eq!(plan.direct_endpoint, None);
            let expected = if downgrade {
                Vec::new()
            } else {
                vec![if recipient == survivor {
                    fixture.reconnecting
                } else {
                    survivor
                }]
            };
            assert_eq!(
                plan.peers
                    .iter()
                    .map(|peer| peer.player_id)
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(plan
                .peers
                .iter()
                .all(|peer| peer.initiate == (recipient < peer.player_id)));
        }
        let mut routed = server
            .message_coordinator
            .routed_player_ids(&fixture.room_id)
            .await
            .unwrap()
            .unwrap();
        routed.sort_unstable();
        let mut expected_routed = vec![fixture.reconnecting, survivor];
        expected_routed.sort_unstable();
        assert_eq!(routed, expected_routed);
        assert!(matches!(
            recv(&mut fixture.existing_rx).await.as_ref(),
            ServerMessage::Pong
        ));
        assert_silent(&mut fixture.existing_rx).await;
        assert_silent(&mut fixture.current_rx).await;
        assert_silent(&mut survivor_rx).await;
    }
}

/// A reconnect baseline lists a seated player whose route was pruned (#2163).
/// That player gets no plan, so it must not count as a mixed-path member.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_plan_ignores_a_seated_player_whose_route_was_pruned() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        coordinator.clone(),
        Arc::new(InMemoryDistributedLock::new()),
        Arc::new(InMemoryDatabase::new()),
    )
    .await;
    let mut fixture = setup_mesh_reconnect_with_ready(&server, 16, 16, true, false, 3).await;
    let (pruned, _pruned_rx) = register_client(&server).await;
    server.set_client_protocol(&pruned, v3_relay_only());
    assert!(server
        .database
        .add_player_to_room(&fixture.room_id, player_info(pruned, "pruned"))
        .await
        .unwrap());
    server
        .connection_manager
        .assign_client_to_room(&pruned, fixture.room_id)
        .await;
    assert!(coordinator
        .local_clients
        .write()
        .await
        .remove(&pruned)
        .is_some());

    assert!(
        server
            .handle_reconnect(
                &fixture.current,
                &fixture.reconnecting,
                &fixture.room_id,
                &fixture.token,
            )
            .await
    );
    let baseline = recv(&mut fixture.current_rx).await;
    let ServerMessage::Reconnected(baseline) = baseline.as_ref() else {
        panic!("expected Reconnected, got {baseline:?}");
    };
    assert!(baseline
        .current_players
        .iter()
        .any(|player| player.id == pruned));
    let plan = recv(&mut fixture.current_rx).await;
    let ServerMessage::SessionPlan(plan) = plan.as_ref() else {
        panic!("expected SessionPlan, got {plan:?}");
    };
    assert_eq!(
        plan.peers
            .iter()
            .map(|peer| peer.player_id)
            .collect::<Vec<_>>(),
        [fixture.existing]
    );
    assert_eq!(
        server
            .metrics
            .snapshot()
            .await
            .transport
            .mixed_path_members_observed,
        0,
        "no live member lacks the plan's transport"
    );
}

/// Preserve complete opaque signals and generations at the canonical byte boundary.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn signal_sizing_preserves_opaque_payloads_at_the_exact_boundary() {
    for payload in [
        json!({"Offer": format!("v=0\r\n{}", "a=candidate:1 1 UDP 2122260223 192.0.2.1 5000 typ host\r\n".repeat(64))}),
        json!({"opaque雪": ["\n\t\u{0000}\"\\😀".repeat(64), i64::MIN, u64::MAX, -0.0, 1e200, null, false]}),
    ] {
        let bytes = payload_len(&payload);
        for cap in [bytes, bytes - 1] {
            let server = create_test_server_with_signal_policy(600, 60, cap).await;
            let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
            let generation = crate::protocol::SessionGeneration::new_v4();
            server
                .handle_signal_in_generation(&alice, bob, generation, payload.clone())
                .await;
            if cap == bytes {
                let message = recv(&mut bob_rx).await;
                let ServerMessage::Signal {
                    from,
                    generation: actual_generation,
                    signal,
                } = message.as_ref()
                else {
                    panic!("expected signal: {message:?}");
                };
                assert_eq!(*from, alice);
                assert_eq!(*actual_generation, generation);
                assert_eq!(signal, &payload);
                assert_silent(&mut alice_rx).await;
            } else {
                assert_eq!(
                    error_code(recv(&mut alice_rx).await.as_ref()),
                    Some(ErrorCode::SignalTooLarge)
                );
                assert_silent(&mut bob_rx).await;
            }
        }
    }
}

/// Keep membership and filter order while reusing the routed roster (#1442).
#[test]
fn routed_roster_reuses_storage_and_preserves_membership() {
    use super::signaling::sorted_routed_player_ids;
    for values in [vec![], vec![3], vec![4, 1, 3, 1, 2], vec![1, 2, 3, 4]] {
        let mut routed: Vec<_> = values.iter().copied().map(PlayerId::from_u128).collect();
        routed.reserve(8);
        let pointer = routed.as_ptr();
        let capacity = routed.capacity();
        let sorted = sorted_routed_player_ids(routed);
        assert_eq!(sorted.as_ptr(), pointer);
        assert_eq!(sorted.capacity(), capacity);
        assert_eq!(sorted.len(), values.len());
        for id in 0..=5 {
            assert_eq!(
                sorted.binary_search(&PlayerId::from_u128(id)).is_ok(),
                values.contains(&id)
            );
        }
        let candidates: Vec<_> = [5_u128, 3, 1, 4, 0, 2].map(PlayerId::from_u128).into();
        let old: std::collections::HashSet<_> = sorted.iter().copied().collect();
        let expected: Vec<_> = candidates
            .iter()
            .copied()
            .filter(|id| old.contains(id))
            .collect();
        let actual: Vec<_> = candidates
            .iter()
            .copied()
            .filter(|id| sorted.binary_search(id).is_ok())
            .collect();
        assert_eq!(actual, expected);
    }
}

async fn register_refusal_source(
    server: &Arc<EnhancedGameServer>,
) -> (
    PlayerId,
    crate::coordination::outbound_queue::OutboundReceiver,
    uuid::Uuid,
) {
    let (sender, mut receiver) = crate::coordination::outbound_queue::channel(1, 4);
    let player = server
        .connection_manager
        .register_classified_client(
            crate::coordination::DeliverySender::classified(sender),
            crate::coordination::ConnectionCloseSignal::detached(),
            next_addr(),
            server.instance_id,
        )
        .await
        .unwrap();
    server.set_client_protocol(&player, v3_webrtc());
    server
        .handle_join_room(
            &player,
            "refusal-room".into(),
            Some("RPL685".into()),
            "Alice".into(),
            Some(3),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    let baseline = recv_refusal_source(&mut receiver).await;
    let ServerMessage::RoomJoined(payload) = baseline.as_ref() else {
        panic!("expected the source's real joined baseline: {baseline:?}");
    };
    assert_eq!(payload.player_id, player);
    let room = payload.room_id;
    loop {
        match receiver.try_recv() {
            Ok(queued) => assert!(matches!(queued.payload,
                crate::coordination::outbound_queue::OutboundPayload::Message(message)
                if matches!(message.as_ref(), ServerMessage::LobbyStateChanged { .. }))),
            Err(crate::coordination::outbound_queue::TryReceiveError::Empty) => break,
            Err(error) => panic!("source queue closed during join: {error:?}"),
        }
    }
    (player, receiver, room)
}

async fn recv_refusal_source(
    receiver: &mut crate::coordination::outbound_queue::OutboundReceiver,
) -> Arc<ServerMessage> {
    let queued = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let crate::coordination::outbound_queue::OutboundPayload::Message(message) = queued.payload
    else {
        panic!("expected a control message");
    };
    message
}

async fn assert_running_mesh_signaling_live(blocked_signal: bool, report_while_blocked: bool) {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let (alice, mut alice_rx, room) = register_refusal_source(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    let (charlie, mut charlie_rx) = register_client(&server).await;
    for (player, name) in [(bob, "Bob"), (charlie, "Charlie")] {
        server.set_client_protocol(&player, v3_webrtc());
        server
            .handle_join_room(
                &player,
                "refusal-room".into(),
                Some("RPL685".into()),
                name.into(),
                Some(3),
                Some(false),
                None,
                None,
                None,
            )
            .await;
        loop {
            match alice_rx.try_recv() {
                Ok(queued) => assert!(
                    matches!(queued.payload, crate::coordination::outbound_queue::OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::PlayerJoined { .. } | ServerMessage::LobbyStateChanged { .. }))
                ),
                Err(crate::coordination::outbound_queue::TryReceiveError::Empty) => break,
                Err(error) => panic!("the joined source queue must stay open: {error:?}"),
            }
        }
    }
    for player in [alice, bob, charlie] {
        server.handle_player_ready(&player).await;
        assert!(matches!(
            recv_refusal_source(&mut alice_rx).await.as_ref(),
            ServerMessage::LobbyStateChanged { .. }
        ));
    }
    server.handle_start_game(&bob).await;
    assert!(matches!(
        recv_refusal_source(&mut alice_rx).await.as_ref(),
        ServerMessage::GameStarting { .. }
    ));
    let plan = recv_refusal_source(&mut alice_rx).await;
    let ServerMessage::SessionPlan(plan) = plan.as_ref() else {
        panic!("expected a real finalized plan: {plan:?}");
    };
    assert_eq!(plan.transport, Transport::WebRtc);
    assert_eq!(plan.topology, Topology::Mesh);
    let generation = plan.generation;
    for receiver in [&mut bob_rx, &mut charlie_rx] {
        let mut saw_plan = false;
        loop {
            match receiver.try_recv() {
                Ok(message) => {
                    if let ServerMessage::SessionPlan(peer_plan) = message.as_ref() {
                        assert_eq!(peer_plan.generation, generation);
                        assert!(!saw_plan);
                        saw_plan = true;
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(error) => panic!("the healthy peer queue must stay open: {error:?}"),
            }
        }
        assert!(saw_plan);
    }
    for _ in 0..4 {
        server
            .message_coordinator
            .send_to_player(&alice, Arc::new(ServerMessage::Pong))
            .await
            .unwrap();
    }
    let request_server = server.clone();
    let request = tokio::spawn(async move {
        if blocked_signal {
            request_server
                .handle_signal_in_generation(
                    &charlie,
                    alice,
                    generation,
                    json!({"Offer": "held mesh"}),
                )
                .await;
        } else {
            request_server.handle_authority_request(&alice, true).await;
        }
    });
    timeout(Duration::from_secs(1), async {
        while server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Acquire)
            == 0
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert!(!request.is_finished());
    let mut successor = if blocked_signal {
        let lifecycle = server
            .connection_manager
            .client_lifecycle(&charlie)
            .unwrap();
        let attempts = lifecycle.lock_attempt_count_for_test();
        let successor_server = server.clone();
        let successor = tokio::spawn(async move {
            successor_server
                .handle_signal_in_generation(
                    &charlie,
                    bob,
                    generation,
                    json!({"candidate": "later source signal"}),
                )
                .await;
        });
        timeout(
            Duration::from_secs(1),
            lifecycle.wait_for_lock_attempt_after_for_test(attempts),
        )
        .await
        .expect("the next source signal reaches its lifecycle");
        assert!(
            !successor.is_finished(),
            "one source must retain order across different targets"
        );
        Some(successor)
    } else {
        None
    };
    let report = if report_while_blocked {
        let report_server = server.clone();
        let report = tokio::spawn(async move {
            report_server
                .handle_client_message(
                    &alice,
                    ClientMessage::TransportStatus {
                        transport: Transport::WebRtc,
                        connected: true,
                    },
                )
                .await;
        });
        timeout(Duration::from_secs(1), async {
            while server.metrics.p2p_established.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the report reaches room admission after accepting its state");
        tokio::task::yield_now().await;
        Some(report)
    } else {
        None
    };
    timeout(
        Duration::from_millis(10),
        server.handle_signal_in_generation(
            &bob,
            charlie,
            generation,
            json!({"Offer": "healthy mesh"}),
        ),
    )
    .await
    .expect("a held control delivery cannot stop a healthy mesh offer");
    if report_while_blocked {
        for receiver in [&mut bob_rx, &mut charlie_rx] {
            let status = recv(receiver).await;
            assert!(
                matches!(status.as_ref(), ServerMessage::PeerTransportStatus {
                peer_id, transport: Transport::WebRtc, connected: true,
            } if *peer_id == alice)
            );
        }
        timeout(Duration::from_millis(10), report.unwrap())
            .await
            .expect("an informational report must pass an unrelated slow signal")
            .unwrap();
    }
    assert!(
        matches!(recv(&mut charlie_rx).await.as_ref(), ServerMessage::Signal { from, generation: actual, signal } if *from == bob && *actual == generation && *signal == json!({"Offer": "healthy mesh"}))
    );
    if let Some(successor) = successor.as_mut() {
        assert!(
            timeout(Duration::from_millis(10), successor).await.is_err(),
            "a later signal from the held source cannot reach its healthy target first"
        );
        let pending = bob_rx.try_recv();
        assert!(matches!(pending, Err(mpsc::error::TryRecvError::Empty)));
    }
    for _ in 0..4 {
        assert!(matches!(
            recv_refusal_source(&mut alice_rx).await.as_ref(),
            ServerMessage::Pong
        ));
    }
    request.await.unwrap();
    let response = recv_refusal_source(&mut alice_rx).await;
    if blocked_signal {
        assert!(
            matches!(response.as_ref(), ServerMessage::Signal { from, generation: actual, signal }
            if *from == charlie && *actual == generation && *signal == json!({"Offer": "held mesh"}))
        );
    } else {
        assert!(matches!(
            response.as_ref(),
            ServerMessage::AuthorityResponse {
                granted: false,
                error_code: Some(ErrorCode::AuthorityNotSupported),
                ..
            }
        ));
    }
    if let Some(successor) = successor {
        successor.await.unwrap();
        assert!(
            matches!(recv(&mut bob_rx).await.as_ref(), ServerMessage::Signal { from, generation: actual, signal }
            if *from == charlie && *actual == generation && *signal == json!({"candidate": "later source signal"}))
        );
    }
    let pending = alice_rx.try_recv();
    assert!(matches!(
        pending,
        Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
    ));
    for receiver in [&mut bob_rx, &mut charlie_rx] {
        let pending = receiver.try_recv();
        assert!(matches!(pending, Err(mpsc::error::TryRecvError::Empty)));
    }
    assert_eq!(server.get_client_room(&alice).await, Some(room));
}

/// #826: a held authority refusal cannot stop healthy mesh offers.
#[tokio::test(start_paused = true)]
async fn authority_refusal_keeps_running_mesh_signaling_live() {
    assert_running_mesh_signaling_live(false, false).await;
}

/// #826: a slow signal target cannot stop offers between healthy peers.
#[tokio::test(start_paused = true)]
async fn backpressured_signal_keeps_running_mesh_signaling_live() {
    assert_running_mesh_signaling_live(true, false).await;
}

/// #826: a report queued behind slow ICE must not stop healthy mesh offers.
#[tokio::test(start_paused = true)]
async fn transport_report_during_backpressured_signal_keeps_mesh_live() {
    assert_running_mesh_signaling_live(true, true).await;
}

async fn assert_signal_refusal_releases_room(refusal: &str) {
    let server = create_test_server_with_signals(1).await;
    let (alice, mut alice_rx, room) = register_refusal_source(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    let (charlie, mut charlie_rx) = register_client(&server).await;
    for (player, name) in [(bob, "Bob"), (charlie, "Charlie")] {
        assert!(server
            .database
            .add_player_to_room(&room, player_info(player, name))
            .await
            .unwrap());
        server.set_client_protocol(&player, v3_webrtc());
        server
            .connection_manager
            .assign_client_to_room(&player, room)
            .await;
    }
    if refusal == "valid_budget_spent" {
        server
            .handle_signal(&alice, bob, json!({"candidate": "first"}))
            .await;
        assert!(
            matches!(recv(&mut bob_rx).await.as_ref(), ServerMessage::Signal { signal, .. }
                if *signal == json!({"candidate": "first"}))
        );
    }
    for _ in 0..4 {
        server
            .message_coordinator
            .send_to_player(&alice, Arc::new(ServerMessage::Pong))
            .await
            .unwrap();
    }
    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&room)
        .await;
    let mut rejected = Box::pin(server.handle_signal(&alice, bob, json!({"candidate": "refused"})));
    assert!(futures_util::poll!(&mut rejected).is_pending());
    match refusal {
        "sender_unrouted" => server
            .message_coordinator
            .register_local_client(
                alice,
                None,
                server
                    .connection_manager
                    .client_delivery_handle(&alice)
                    .unwrap(),
            )
            .await
            .unwrap(),
        "target_replaced" => server
            .connection_manager
            .bump_game_data_epoch_for_test(&bob),
        "valid_budget_spent" => {}
        "route_lookup_failed" | "route_lookup_canceled" => server
            .message_coordinator
            .fail_next_routed_player_pair_for_test(),
        _ => unreachable!(),
    }
    drop(guard);
    assert!(futures_util::poll!(&mut rejected).is_pending());
    timeout(Duration::from_secs(1), async {
        while server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("refusal worker reaches actual reply backpressure");
    assert_eq!(
        server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed),
        1
    );
    let rejected = if refusal == "route_lookup_canceled" {
        drop(rejected);
        let lifecycle = server.connection_manager.client_lifecycle(&alice).unwrap();
        assert!(futures_util::poll!(&mut Box::pin(lifecycle.lock())).is_pending());
        None
    } else {
        Some(rejected)
    };
    let mut room_available = Box::pin(server.message_coordinator.lock_room_event_mutation(&room));
    let released = futures_util::poll!(&mut room_available);
    assert!(
        released.is_ready(),
        "{refusal}: the reply queue must not retain the room gate"
    );
    drop(released);
    drop(room_available);
    let generation = uuid::Uuid::new_v4();
    server
        .handle_signal_in_generation(&bob, charlie, generation, json!({"Offer": "healthy"}))
        .await;
    assert!(
        matches!(recv(&mut charlie_rx).await.as_ref(), ServerMessage::Signal { from, generation: actual, signal }
            if *from == bob && *actual == generation && *signal == json!({"Offer": "healthy"}))
    );
    server
        .handle_signal_in_generation(&charlie, bob, generation, json!({"Answer": "healthy"}))
        .await;
    assert!(
        matches!(recv(&mut bob_rx).await.as_ref(), ServerMessage::Signal { from, generation: actual, signal }
        if *from == charlie && *actual == generation && *signal == json!({"Answer": "healthy"}))
    );
    for _ in 0..4 {
        assert!(matches!(
            recv_refusal_source(&mut alice_rx).await.as_ref(),
            ServerMessage::Pong
        ));
    }
    if let Some(rejected) = rejected {
        rejected.await;
    }
    assert_eq!(
        error_code(recv_refusal_source(&mut alice_rx).await.as_ref()),
        Some(match refusal {
            "sender_unrouted" => ErrorCode::NotInRoom,
            "target_replaced" => ErrorCode::SignalTargetNotFound,
            "valid_budget_spent" => ErrorCode::SignalRateLimited,
            "route_lookup_failed" | "route_lookup_canceled" => ErrorCode::InternalError,
            _ => unreachable!(),
        })
    );
    let alice_tail = alice_rx.try_recv();
    assert!(matches!(
        alice_tail,
        Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
    ));
    let bob_tail = bob_rx.try_recv();
    assert!(matches!(bob_tail, Err(mpsc::error::TryRecvError::Empty)));
    let charlie_tail = charlie_rx.try_recv();
    assert!(matches!(
        charlie_tail,
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

/// A stale source refusal cannot delay another peer's offer.
#[tokio::test(start_paused = true)]
async fn unrouted_signal_source_releases_room_before_reply_backpressure() {
    assert_signal_refusal_releases_room("sender_unrouted").await;
}

/// A changed target refusal cannot delay another peer's offer.
#[tokio::test(start_paused = true)]
async fn replaced_signal_target_releases_room_before_reply_backpressure() {
    assert_signal_refusal_releases_room("target_replaced").await;
}

/// A refused dispatch cannot delay another peer's offer.
#[tokio::test(start_paused = true)]
async fn spent_signal_budget_releases_room_before_reply_backpressure() {
    assert_signal_refusal_releases_room("valid_budget_spent").await;
}

/// #826: lookup failures release the room while retaining their reply.
#[tokio::test(start_paused = true)]
async fn failed_signal_route_lookup_keeps_other_peer_signaling_live() {
    assert_signal_refusal_releases_room("route_lookup_failed").await;
}

/// #826: canceling the caller cannot discard a backpressured lookup failure.
#[tokio::test(start_paused = true)]
async fn canceled_signal_route_lookup_failure_retains_reply_and_source_order() {
    assert_signal_refusal_releases_room("route_lookup_canceled").await;
}

/// A failed metadata write must not keep healthy offers behind the reply queue.
#[tokio::test(start_paused = true)]
async fn failed_peer_metadata_releases_the_room_before_reply_backpressure() {
    let server = create_test_server().await;
    let (alice, mut alice_rx, room) = register_refusal_source(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    let (charlie, mut charlie_rx) = register_client(&server).await;
    for (player, name) in [(bob, "Bob"), (charlie, "Charlie")] {
        assert!(server
            .database
            .add_player_to_room(&room, player_info(player, name))
            .await
            .unwrap());
        server.set_client_protocol(&player, v3_webrtc());
        server
            .connection_manager
            .assign_client_to_room(&player, room)
            .await;
    }
    assert!(server
        .database
        .remove_player_from_room(&room, &alice)
        .await
        .unwrap()
        .is_some());
    for _ in 0..4 {
        server
            .message_coordinator
            .send_to_player(&alice, Arc::new(ServerMessage::Pong))
            .await
            .unwrap();
    }
    let caller = {
        let server = server.clone();
        tokio::spawn(async move {
            server
                .handle_provide_connection_info(
                    &alice,
                    ConnectionInfo::Direct {
                        host: "192.0.2.1".into(),
                        port: 7777,
                    },
                )
                .await;
        })
    };
    timeout(Duration::from_secs(1), async {
        while server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("failed metadata reaches its full reply queue");
    let mut available = Box::pin(server.message_coordinator.lock_room_event_mutation(&room));
    let released = futures_util::poll!(&mut available);
    assert!(
        released.is_ready(),
        "failed metadata must release the room gate before replying"
    );
    drop(released);
    drop(available);
    let generation = uuid::Uuid::new_v4();
    server
        .handle_signal_in_generation(
            &bob,
            charlie,
            generation,
            json!({"Offer": "after-metadata-failure"}),
        )
        .await;
    assert!(
        matches!(recv(&mut charlie_rx).await.as_ref(), ServerMessage::Signal {from, generation: actual, signal}
        if *from == bob && *actual == generation && *signal == json!({"Offer": "after-metadata-failure"}))
    );
    for _ in 0..4 {
        assert!(matches!(
            recv_refusal_source(&mut alice_rx).await.as_ref(),
            ServerMessage::Pong
        ));
    }
    caller.await.unwrap();
    assert_eq!(
        error_code(recv_refusal_source(&mut alice_rx).await.as_ref()),
        Some(ErrorCode::InternalError)
    );
    let alice_tail = alice_rx.try_recv();
    assert!(matches!(
        alice_tail,
        Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
    ));
    let bob_tail = bob_rx.try_recv();
    assert!(matches!(bob_tail, Err(mpsc::error::TryRecvError::Empty)));
    let charlie_tail = charlie_rx.try_recv();
    assert!(matches!(
        charlie_tail,
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

/// A refused room setting must release live signaling before its reply can wait.
#[tokio::test(start_paused = true)]
async fn room_setting_refusals_release_the_room_before_reply_backpressure() {
    for unban in [false, true] {
        let server = create_test_server_with_session(mesh_session_config()).await;
        let (alice, mut alice_rx, room) = register_refusal_source(&server).await;
        let (bob, mut bob_rx) = register_client(&server).await;
        let (charlie, mut charlie_rx) = register_client(&server).await;
        for (player, name) in [(bob, "Bob"), (charlie, "Charlie")] {
            server.set_client_protocol(&player, v3_webrtc());
            server
                .handle_join_room(
                    &player,
                    "refusal-room".into(),
                    Some("RPL685".into()),
                    name.into(),
                    Some(3),
                    Some(false),
                    None,
                    None,
                    None,
                )
                .await;
            loop {
                match alice_rx.try_recv() {
                    Ok(queued) => assert!(
                        matches!(queued.payload, crate::coordination::outbound_queue::OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::PlayerJoined { .. } | ServerMessage::LobbyStateChanged { .. }))
                    ),
                    Err(crate::coordination::outbound_queue::TryReceiveError::Empty) => break,
                    Err(error) => panic!("the joined source queue must stay open: {error:?}"),
                }
            }
        }
        for player in [alice, bob, charlie] {
            server.handle_player_ready(&player).await;
            assert!(matches!(
                recv_refusal_source(&mut alice_rx).await.as_ref(),
                ServerMessage::LobbyStateChanged { .. }
            ));
        }
        server.handle_start_game(&bob).await;
        assert!(matches!(
            recv_refusal_source(&mut alice_rx).await.as_ref(),
            ServerMessage::GameStarting { .. }
        ));
        let plan = recv_refusal_source(&mut alice_rx).await;
        let ServerMessage::SessionPlan(plan) = plan.as_ref() else {
            panic!("expected a real finalized plan: {plan:?}");
        };
        assert_eq!(plan.transport, Transport::WebRtc);
        assert_eq!(plan.topology, Topology::Mesh);
        let generation = plan.generation;
        for receiver in [&mut bob_rx, &mut charlie_rx] {
            let mut saw_plan = false;
            loop {
                match receiver.try_recv() {
                    Ok(message) => {
                        if let ServerMessage::SessionPlan(peer_plan) = message.as_ref() {
                            assert_eq!(peer_plan.generation, generation);
                            assert!(!saw_plan);
                            saw_plan = true;
                        }
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(error) => panic!("the healthy peer queue must stay open: {error:?}"),
                }
            }
            assert!(saw_plan);
        }
        for _ in 0..4 {
            server
                .message_coordinator
                .send_to_player(&alice, Arc::new(ServerMessage::Pong))
                .await
                .unwrap();
        }
        let operation_id = crate::protocol::RoomOperationId::new_v4();
        let caller = {
            let server = server.clone();
            tokio::spawn(async move {
                if unban {
                    server
                        .handle_unban_player_operation(&alice, operation_id, bob)
                        .await;
                } else {
                    server
                        .handle_set_room_access_operation(&alice, operation_id, None)
                        .await;
                }
            })
        };
        timeout(Duration::from_secs(1), async {
            while server
                .metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed)
                == 0
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("refused room setting reaches its full reply queue");
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        let mut available = Box::pin(server.message_coordinator.lock_room_event_mutation(&room));
        let released = futures_util::poll!(&mut available);
        assert!(
            released.is_ready(),
            "refused room setting must release the room gate before replying"
        );
        drop(released);
        drop(available);
        server
            .handle_signal_in_generation(
                &bob,
                charlie,
                generation,
                json!({"Offer": "after-room-setting-refusal"}),
            )
            .await;
        assert!(
            matches!(recv(&mut charlie_rx).await.as_ref(), ServerMessage::Signal {from, generation: actual, signal}
        if *from == bob && *actual == generation && *signal == json!({"Offer": "after-room-setting-refusal"}))
        );
        for _ in 0..4 {
            assert!(matches!(
                recv_refusal_source(&mut alice_rx).await.as_ref(),
                ServerMessage::Pong
            ));
        }
        let response = recv_refusal_source(&mut alice_rx).await;
        let ServerMessage::RoomOperationResult {
            operation_id: actual,
            result,
        } = response.as_ref()
        else {
            panic!("expected the correlated room-setting refusal: {response:?}");
        };
        assert_eq!(*actual, operation_id);
        assert!(matches!(
            result.as_ref(),
            crate::protocol::RoomOperationResult::OperationFailed {
                error_code: Some(ErrorCode::NotRoomAuthority),
                ..
            }
        ));
        let alice_tail = alice_rx.try_recv();
        assert!(matches!(
            alice_tail,
            Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
        ));
        let bob_tail = bob_rx.try_recv();
        assert!(matches!(bob_tail, Err(mpsc::error::TryRecvError::Empty)));
        let charlie_tail = charlie_rx.try_recv();
        assert!(matches!(
            charlie_tail,
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}

/// #826: a route lookup failure must leave an explicit retryable result.
#[tokio::test(start_paused = true)]
async fn signal_route_lookup_failure_replies_and_preserves_retry_budget() {
    let server = create_test_server_with_signals(1).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    let room = uuid::Uuid::new_v4();
    for player in [alice, bob] {
        server.set_client_protocol(&player, v3_webrtc());
        server
            .connection_manager
            .assign_client_to_room(&player, room)
            .await;
    }
    server
        .message_coordinator
        .fail_next_routed_player_pair_for_test();
    server
        .handle_signal(&alice, bob, json!({"Offer": "retry"}))
        .await;
    assert_eq!(
        error_code(recv(&mut alice_rx).await.as_ref()),
        Some(ErrorCode::InternalError)
    );
    assert_eq!(valid_signal_budget_used(&server, &alice).await, 0);
    assert_silent(&mut bob_rx).await;
    server
        .handle_signal(&alice, bob, json!({"Offer": "retry"}))
        .await;
    assert!(
        matches!(recv(&mut bob_rx).await.as_ref(), ServerMessage::Signal { from, signal, .. } if *from == alice && *signal == json!({"Offer": "retry"}))
    );
    assert_eq!(valid_signal_budget_used(&server, &alice).await, 1);
}

#[tokio::test]
#[ignore = "isolated WebRTC eligibility lookup profile"]
async fn webrtc_eligibility_lookup_profile() {
    let server = create_test_server().await;
    let (player, _receiver) = register_client(&server).await;
    server.set_client_protocol(&player, v3_webrtc());
    for round in 0..6 {
        for combined in [false, true] {
            let started = tokio::time::Instant::now();
            for _ in 0..200_000 {
                let eligible = if combined {
                    server.supports_webrtc_signaling(&player)
                } else {
                    server.client_supports_v3(&player)
                        && server.client_supports_transport(&player, Transport::WebRtc)
                };
                assert!(std::hint::black_box(eligible));
            }
            println!(
                "WEBRTC_ELIGIBILITY round={round} combined={combined} elapsed_us={}",
                started.elapsed().as_micros()
            );
        }
    }
}

#[tokio::test]
async fn signaling_eligibility_uses_one_current_protocol_profile() {
    let server = create_test_server().await;
    let (player, _receiver) = register_client(&server).await;
    for version in [0, 2, 3, 4, u16::MAX] {
        for mask in 0_u8..8 {
            for topologies in [
                vec![],
                vec![Topology::Relay],
                vec![Topology::Host, Topology::Mesh],
            ] {
                server.set_client_protocol(
                    &player,
                    NegotiatedProtocol {
                        version,
                        transports: [Transport::Relay, Transport::Direct, Transport::WebRtc]
                            .into_iter()
                            .enumerate()
                            .filter(|(index, _)| mask & (1 << index) != 0)
                            .map(|(_, transport)| transport)
                            .collect(),
                        topologies,
                    },
                );
                assert_eq!(
                    server.supports_webrtc_signaling(&player),
                    version >= 3 && mask & 4 != 0,
                    "version={version} transport_mask={mask}"
                );
            }
        }
    }
    server.disconnect_client(&player).await;
    assert!(!server.supports_webrtc_signaling(&player));
}

/// #826: source eviction during target backpressure cancels the offer.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn parked_offer_is_canceled_when_source_is_evicted() {
    let server = create_test_server().await;
    let (alice, alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    let room = server.get_client_room(&alice).await.unwrap();
    let coordinator = server.message_coordinator.as_ref();
    let close = server.connection_manager.close_signal_for(&alice).unwrap();
    for (player, capacity) in [
        (alice, alice_rx.max_capacity()),
        (bob, bob_rx.max_capacity()),
    ] {
        for _ in 0..capacity {
            assert!(coordinator
                .send_to_player_in_room(&player, &room, Arc::new(ServerMessage::Pong))
                .await
                .unwrap());
        }
    }

    let eviction = coordinator.send_to_player_in_room(&alice, &room, Arc::new(ServerMessage::Pong));
    tokio::pin!(eviction);
    assert!(futures_util::poll!(&mut eviction).is_pending());
    // Give the offer a later capacity deadline than the source's eviction.
    tokio::time::advance(Duration::from_millis(100)).await;
    let offer_server = Arc::clone(&server);
    let offer = tokio::spawn(async move {
        offer_server
            .handle_client_message(
                &alice,
                ClientMessage::Signal {
                    to: bob,
                    generation: uuid::Uuid::new_v4(),
                    signal: json!({"Offer": "from a closing socket"}),
                },
            )
            .await;
    });
    timeout(Duration::from_secs(1), async {
        while server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            < 2
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the offer waits for target capacity");

    assert!(!eviction.await.unwrap());
    assert_eq!(
        close.requested_reason(),
        Some(crate::coordination::CloseReason::SlowConsumer)
    );
    assert_eq!(
        coordinator
            .routed_player_pair(&room, &alice, &bob)
            .await
            .unwrap(),
        Some([false, true])
    );
    assert_eq!(server.get_client_room(&alice).await, Some(room));
    let publication_gate = timeout(
        Duration::from_millis(10),
        coordinator.lock_room_event_mutation(&room),
    )
    .await
    .expect("source eviction must release room publication before target capacity returns");
    drop(publication_gate);
    assert_eq!(bob_rx.len(), bob_rx.max_capacity());
    for _ in 0..bob_rx.max_capacity() {
        assert!(matches!(
            recv(&mut bob_rx).await.as_ref(),
            ServerMessage::Pong
        ));
    }
    offer.await.unwrap();
    let tail = bob_rx.try_recv();
    assert!(
        matches!(tail, Err(mpsc::error::TryRecvError::Empty)),
        "target received an offer after the server evicted its sender: {tail:?}"
    );
}

/// A closed target queue must not turn an admitted offer into silent success.
#[tokio::test]
async fn closed_signal_target_returns_delivery_failure() {
    let server = create_test_server().await;
    let (alice, mut alice_rx, bob, bob_rx) = webrtc_pair_in_room(&server).await;
    drop(bob_rx);
    server
        .handle_signal(&alice, bob, json!({"Offer": "closed-target"}))
        .await;
    let response = recv(&mut alice_rx).await;
    assert_eq!(
        error_code(response.as_ref()),
        Some(ErrorCode::SignalTargetNotFound)
    );
}

/// Failure replies retain source order and survive observer cancellation without holding the room.
#[tokio::test(start_paused = true)]
async fn canceled_signal_delivery_failure_releases_room_before_reply_backpressure() {
    let server = create_test_server().await;
    let (alice, mut alice_rx, bob, bob_rx) = webrtc_pair_in_room(&server).await;
    let room = server.get_client_room(&alice).await.unwrap();
    for _ in 0..alice_rx.max_capacity() {
        server
            .message_coordinator
            .send_to_player(&alice, Arc::new(ServerMessage::Pong))
            .await
            .unwrap();
    }
    drop(bob_rx);
    let mut signal = Box::pin(server.handle_signal(&alice, bob, json!({"Offer":"closed-target"})));
    assert!(futures_util::poll!(&mut signal).is_pending());
    timeout(Duration::from_secs(1), async {
        while server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("failure reply reaches source backpressure");
    drop(signal);
    let lifecycle = server.connection_manager.client_lifecycle(&alice).unwrap();
    let mut source = Box::pin(Arc::clone(&lifecycle).lock_owned());
    assert!(futures_util::poll!(&mut source).is_pending());
    let room_guard = timeout(
        Duration::from_millis(20),
        server.message_coordinator.lock_room_event_mutation(&room),
    )
    .await
    .expect("reply backpressure must release the room fence");
    drop(room_guard);
    for _ in 0..alice_rx.max_capacity() {
        assert!(matches!(
            recv(&mut alice_rx).await.as_ref(),
            ServerMessage::Pong
        ));
    }
    assert_eq!(
        error_code(recv(&mut alice_rx).await.as_ref()),
        Some(ErrorCode::SignalTargetNotFound)
    );
    timeout(Duration::from_secs(1), &mut source)
        .await
        .expect("owned refusal releases the source after delivery");
}

/// An expired target grace window produces a refusal after the admitted send fails.
#[tokio::test(start_paused = true)]
async fn slow_signal_target_returns_delivery_failure_after_grace() {
    let server = create_test_server().await;
    let (alice, mut alice_rx, bob, mut bob_rx) = webrtc_pair_in_room(&server).await;
    for _ in 0..bob_rx.max_capacity() {
        server
            .message_coordinator
            .send_to_player(&bob, Arc::new(ServerMessage::Pong))
            .await
            .unwrap();
    }
    server
        .handle_signal(&alice, bob, json!({"Answer":"slow-target"}))
        .await;
    assert_eq!(
        error_code(recv(&mut alice_rx).await.as_ref()),
        Some(ErrorCode::SignalTargetNotFound)
    );
    for _ in 0..bob_rx.max_capacity() {
        assert!(matches!(
            recv(&mut bob_rx).await.as_ref(),
            ServerMessage::Pong
        ));
    }
    let tail = bob_rx.try_recv();
    assert!(matches!(tail, Err(mpsc::error::TryRecvError::Empty)));
    assert_eq!(server.metrics.signals_relayed.load(Ordering::Relaxed), 1);
}

/// #826/#636: housekeeping must preserve a running mesh across read waits and cancellation.
#[tokio::test(start_paused = true)]
async fn p2p_session_remains_live_while_cache_pruning_waits_or_is_canceled() {
    let server = create_test_server_with_session(mesh_session_config()).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    for player in [alice, bob] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    let room = create_db_room_with_max(&server, alice, 2).await;
    server
        .database
        .add_player_to_room(&room, player_info(bob, "Bob"))
        .await
        .unwrap();
    for player in [alice, bob] {
        server
            .connection_manager
            .assign_client_to_room(&player, room)
            .await;
    }
    for player in [alice, bob] {
        server.handle_player_ready(&player).await;
    }
    server.handle_start_game(&alice).await;
    let stored = server.active_session_plan(&room).unwrap();
    assert_eq!(
        (stored.topology, stored.transport),
        (Topology::Mesh, Transport::WebRtc)
    );
    let mut generation = None;
    for receiver in [&mut alice_rx, &mut bob_rx] {
        let mut recipient_generation = None;
        loop {
            match receiver.try_recv() {
                Ok(message) => match message.as_ref() {
                    ServerMessage::SessionPlan(plan) => {
                        assert_eq!(plan.peers.len(), 1);
                        assert!(recipient_generation.replace(plan.generation).is_none());
                    }
                    ServerMessage::LobbyStateChanged { .. }
                    | ServerMessage::GameStarting { .. } => {}
                    other => panic!("unexpected mesh setup message: {other:?}"),
                },
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(error) => panic!("mesh setup queue closed: {error:?}"),
            }
        }
        let recipient_generation = recipient_generation.unwrap();
        if let Some(generation) = generation {
            assert_eq!(generation, recipient_generation);
        }
        generation = Some(recipient_generation);
    }
    let generation = generation.unwrap();
    let dead = uuid::Uuid::new_v4();
    server.active_session_plans.insert(dead, stored);
    let database = server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .unwrap();
    for cancel in [false, true] {
        database.pause_next_get_room_by_id_for_test();
        let task_server = server.clone();
        let prune = tokio::spawn(async move { task_server.prune_active_session_plans().await });
        timeout(
            Duration::from_secs(1),
            database.wait_for_paused_get_room_by_id_for_test(),
        )
        .await
        .unwrap();
        let payload = json!({"candidate": if cancel {"canceled scan"} else {"held scan"}});
        timeout(
            Duration::from_secs(1),
            server.handle_signal_in_generation(&alice, bob, generation, payload.clone()),
        )
        .await
        .expect("a waiting cache scan cannot hold P2P room publication");
        assert!(
            matches!(recv(&mut bob_rx).await.as_ref(), ServerMessage::Signal { from, generation: actual_generation, signal } if *from == alice && *actual_generation == generation && *signal == payload)
        );
        assert_eq!(server.active_session_plan(&room), Some(stored));
        assert_eq!(server.active_session_plan(&dead), Some(stored));
        if cancel {
            prune.abort();
            assert!(prune.await.unwrap_err().is_cancelled());
        } else {
            database.release_paused_get_room_by_id_for_test();
            assert_eq!(prune.await.unwrap(), 1);
            assert!(server.active_session_plan(&dead).is_none());
            server.active_session_plans.insert(dead, stored);
        }
    }
    assert_eq!(server.prune_active_session_plans().await, 1);
    assert_eq!(server.active_session_plan(&room), Some(stored));
    let alice_pending = alice_rx.try_recv();
    assert!(matches!(
        alice_pending,
        Err(mpsc::error::TryRecvError::Empty)
    ));
    let bob_pending = bob_rx.try_recv();
    assert!(matches!(bob_pending, Err(mpsc::error::TryRecvError::Empty)));
}
