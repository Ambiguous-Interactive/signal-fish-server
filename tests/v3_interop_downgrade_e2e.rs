//! End-to-end protocol v2/v3 interop and capability-downgrade edge-case tests
//! through the real WebSocket stack (red-green sweep of the highest-risk
//! untested late-join / re-plan / reconnect paths).
//!
//! These suites complement `tests/v3_multipeer_e2e.rs` (mixed-room relay floor,
//! seat-fill late join, reconnect) and `tests/v3_replan_e2e.rs` (host failover,
//! sticky relay floor) by hammering the *interop boundaries* between v2 and v3
//! members and the *capability-downgrade* paths that `docs/protocol.md`'s
//! "Late-join decision table" and "SessionPlan re-issue" sections pin but which
//! have no end-to-end coverage:
//!
//! 1. `incompatible_seat_fills_of_a_running_session_are_rejected` — a joiner
//!    that did not negotiate a finalized `mesh + webrtc` room's sticky pair (a
//!    pure-v2 client, then a relay-only v3 client) is REJECTED at admission
//!    with `ROOM_SESSION_INCOMPATIBLE`; the running session and its incumbents
//!    observe nothing. A session-capable v3 joiner still seat-fills with the
//!    full late-join plan refresh (issue #421: admitting an incapable joiner
//!    would silently split the room's data path).
//! 2. `sticky_relay_floor_survives_v2_leave_then_v3_full_join` — a room that
//!    finalized to the relay floor (a v2 member at finalize) stays relay after
//!    the v2 member leaves and a fresh v3-full member fills the seat: the ladder
//!    is NOT re-run, and every v3 member receives an explicit relay refresh.
//! 3. `host_downgrade_reconnect_reelects_and_empties_downgraded_plan` — the
//!    elected host of a `host + webrtc` session reconnects advertising
//!    relay-only capabilities (protocol 3, no webrtc): the server detects the
//!    host is no longer session-capable, re-elects among the remaining capable
//!    members, emits fresh `SessionPlan`s, and the downgraded client receives a
//!    plan with an EMPTY peers list.
//! 4. `mesh_member_reconnects_as_v2_without_plan_or_peer_leakage` — a member of
//!    a finalized `mesh + webrtc` session reconnects on a fresh v2 socket: its
//!    frozen v2 reconnect wire receives no `SessionPlan`, capable incumbents'
//!    refreshed plans exclude it, and relay `GameData` remains available.
//! 5. `v2_member_leaves_relay_floored_session_no_replan` — a v2 member leaves a
//!    mixed (relay-floored) finalized session: no departure replan is emitted
//!    and the remaining members keep relaying.
//! 6. `non_mesh_v3_member_floors_room_to_relay` — a v3 member that negotiated
//!    `webrtc` but only `topologies: ["relay"]` is in a mesh-preferring room:
//!    the ladder requires ALL members to support the rung, so the room floors to
//!    relay (an explicit no-peer plan for every v3 member), which is the TRUE
//!    contract verified from `src/server/session_policy.rs::all_support`.
//! 7. `room_snapshots_trim_peer_metadata_for_v3_and_keep_the_frozen_v2_shape`
//!    — issues #529/#539: v3 room snapshots (RoomJoined, PlayerJoined,
//!    SpectatorJoined, Reconnected incl. nested replay events, and
//!    correlated RoomOperationResult envelopes) carry no server-internal
//!    `connected_at` join timestamp and no legacy `connection_info` echo
//!    (no `relay.token`, no arbitrary `Custom` JSON), while v2 keeps the
//!    exact frozen shape including both.

mod test_helpers;
mod v3_conformance_helpers;
mod websocket_test_helpers;

use std::{collections::BTreeSet, sync::Arc};

use futures_util::StreamExt;
use serde_json::json;
use signal_fish_server::config::{AppRegistrationEntry, SessionConfig, TurnConfig};
use signal_fish_server::protocol::{
    ClientMessage, ErrorCode, IceServer, LobbyState, PlayerId, RoomJoinedPayload, RoomOperationId,
    RoomOperationRequest, ServerMessage, SessionPlanPayload, Topology, Transport,
    ROOM_OPERATION_IDS_CAPABILITY,
};
use signal_fish_server::server::{EnhancedGameServer, ServerConfig};
use signal_fish_server::websocket::{create_router, websocket_route_v3};
use test_helpers::{test_protocol_config, test_server_config, RunningTestServer};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use v3_conformance_helpers::{await_ready_count, expect_session_plan_strict, ready, send};
use websocket_test_helpers::{
    deadline_after, expect_no_server_message_within, next_matching_server_message_within, WsStream,
};

const APP_ID: &str = "v3-interop-downgrade-app";
const STATIC_STUN_URL: &str = "stun:static.example.com:3478";
const TURN_STUN_URL: &str = "stun:stun.l.google.com:19302";
const SERVER_MESSAGE_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(20);
/// Window in which a forbidden message would have arrived if it were going to.
const SILENCE_WINDOW: tokio::time::Duration = tokio::time::Duration::from_secs(2);

fn app_entry() -> AppRegistrationEntry {
    AppRegistrationEntry {
        app_id: APP_ID.to_string(),
        app_name: "V3 Interop Downgrade App".to_string(),
        max_rooms: Some(10),
        max_players_per_room: Some(8),
        rate_limit_per_minute: Some(600),
        max_relay_bytes: None,
        require_connect_token: None,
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
        "interop/downgrade e2e fixtures intentionally exercise the default [turn] STUN URL"
    );
}

fn session_config_with_topology(default_topology: Topology) -> SessionConfig {
    SessionConfig {
        default_topology,
        ice_servers: vec![IceServer {
            urls: vec![STATIC_STUN_URL.to_string()],
            username: None,
            credential: None,
        }],
        ..SessionConfig::default()
    }
}

fn mesh_session_config() -> SessionConfig {
    session_config_with_topology(Topology::Mesh)
}

fn host_session_config() -> SessionConfig {
    session_config_with_topology(Topology::Host)
}

/// Boot the production router (`/v2` nest + `/v3/ws` alias) around a server
/// built with the given `SessionConfig`, returning the bound address and the
/// server handle (the reconnect test mints the token in-process via the handle
/// rather than receiving it over the wire, like `tests/v3_multipeer_e2e.rs`).
async fn start_server_with_session(
    session: SessionConfig,
) -> (RunningTestServer, Arc<EnhancedGameServer>) {
    let mut server_config: ServerConfig = test_server_config();
    server_config.app_id_allowlist_enabled = true;

    let mut protocol_config = test_protocol_config();
    protocol_config.sdk_compatibility.enforce = false;

    let game_server = EnhancedGameServer::new(
        server_config,
        protocol_config,
        signal_fish_server::config::RelayTypeConfig::default(),
        session,
        signal_fish_server::config::TurnConfig::default(),
        signal_fish_server::database::DatabaseConfig::InMemory,
        signal_fish_server::config::MetricsConfig::default(),
        signal_fish_server::config::CoordinationConfig::default(),
        signal_fish_server::config::TransportSecurityConfig::default(),
        vec![app_entry()],
    )
    .await
    .expect("server builds");

    let enhanced_router = create_router("http://localhost:3000").with_state(game_server.clone());
    let combined_router = axum::Router::new()
        .nest("/v2", enhanced_router)
        .route("/v3/ws", websocket_route_v3("http://localhost:3000"))
        .fallback(|| async { "Use /v2/ws or /v3/ws" })
        .with_state(game_server.clone());

    let running_server = RunningTestServer::spawn(game_server.clone(), combined_router).await;
    (running_server, game_server)
}

async fn connect(addr: std::net::SocketAddr) -> WsStream {
    let url = format!("ws://{addr}/v3/ws");
    let (ws, _) = tokio::time::timeout(tokio::time::Duration::from_secs(10), connect_async(&url))
        .await
        .expect("connect timeout")
        .expect("connect");
    ws
}

/// Authenticate, advertising the given protocol version + capabilities, and
/// assert the negotiated version advertised in `ProtocolInfo`.
async fn authenticate(
    ws: &mut WsStream,
    protocol_version: Option<u16>,
    transports: Option<Vec<Transport>>,
    topologies: Option<Vec<Topology>>,
    expected_version: Option<u16>,
) {
    send(
        ws,
        &ClientMessage::Authenticate {
            app_id: APP_ID.to_string(),
            connect_token: None,
            sdk_version: None,
            platform: None,
            game_data_format: None,
            protocol_version,
            supported_transports: transports,
            supported_topologies: topologies,
            requested_capabilities: None,
            game_data_codecs: None,
        },
    )
    .await;

    next_matching_server_message_within(ws, SERVER_MESSAGE_TIMEOUT, "Authenticated", |message| {
        matches!(message, ServerMessage::Authenticated { .. }).then_some(())
    })
    .await;
    next_matching_server_message_within(ws, SERVER_MESSAGE_TIMEOUT, "ProtocolInfo", |message| {
        match message {
            ServerMessage::ProtocolInfo(info) => {
                assert_eq!(info.protocol_version, expected_version);
                Some(())
            }
            _ => None,
        }
    })
    .await;
}

/// Authenticate as a v3 client supporting webrtc + every topology.
async fn authenticate_v3_full(ws: &mut WsStream) {
    authenticate(
        ws,
        Some(3),
        Some(vec![Transport::Relay, Transport::WebRtc]),
        Some(vec![Topology::Relay, Topology::Host, Topology::Mesh]),
        Some(3),
    )
    .await;
}

/// Authenticate as a v3 client that negotiated the webrtc transport but only
/// the relay topology — session-incapable of any WebRTC selection rung.
async fn authenticate_v3_relay_topology_only(ws: &mut WsStream) {
    authenticate(
        ws,
        Some(3),
        Some(vec![Transport::Relay, Transport::WebRtc]),
        Some(vec![Topology::Relay]),
        Some(3),
    )
    .await;
}

/// Authenticate as a v3 client that is relay-ONLY on both axes (a downgraded
/// reconnector: protocol 3 but no webrtc transport, relay topology only).
async fn authenticate_v3_relay_only(ws: &mut WsStream) {
    authenticate(
        ws,
        Some(3),
        Some(vec![Transport::Relay]),
        Some(vec![Topology::Relay]),
        Some(3),
    )
    .await;
}

/// Authenticate as a pure v2 client on the v3 endpoint (relay-only).
async fn authenticate_v2(ws: &mut WsStream) {
    authenticate(ws, Some(2), None, None, None).await;
}

/// Join (or create) a room for `game_name`, returning the full payload.
async fn join_room(
    ws: &mut WsStream,
    game_name: &str,
    room_code: Option<String>,
    player_name: &str,
    max_players: u8,
) -> Box<RoomJoinedPayload> {
    send(
        ws,
        &ClientMessage::JoinRoom {
            game_name: game_name.to_string(),
            room_code,
            player_name: player_name.to_string(),
            max_players: Some(max_players),
            supports_authority: Some(false),
            relay_transport: None,

            password: None,
            join_only: None,
        },
    )
    .await;

    next_matching_server_message_within(
        ws,
        SERVER_MESSAGE_TIMEOUT,
        "room join response",
        |message| match message {
            ServerMessage::RoomJoined(payload) => Some(payload),
            ServerMessage::RoomJoinFailed { reason, error_code } => {
                panic!("room join failed: {reason} ({error_code:?})")
            }
            _ => None,
        },
    )
    .await
}

/// Skip to `GameStarting`, then return the `SessionPlan` that must immediately
/// follow it (panics on any other interleaved `ServerMessage`).
async fn expect_finalize_plan(ws: &mut WsStream, who: &str) -> Box<SessionPlanPayload> {
    next_matching_server_message_within(
        ws,
        SERVER_MESSAGE_TIMEOUT,
        "finalization GameStarting",
        |message| match message {
            ServerMessage::GameStarting { .. } => Some(()),
            ServerMessage::SessionPlan(_) => {
                panic!("{who}: SessionPlan must not arrive before GameStarting")
            }
            _ => None,
        },
    )
    .await;
    expect_session_plan_strict(ws, who).await
}

fn assert_relay_floor_plan(plan: &SessionPlanPayload, who: &str) {
    assert_eq!(plan.topology, Topology::Relay, "{who} topology");
    assert_eq!(plan.transport, Transport::Relay, "{who} transport");
    assert_eq!(plan.host, None, "{who} relay plan must not name a host");
    assert!(plan.peers.is_empty(), "{who} relay plan must have no peers");
    assert!(
        plan.ice_servers.is_empty(),
        "{who} relay plan must not carry ICE"
    );
    assert_eq!(plan.fallback, Transport::Relay, "{who} fallback");
}

/// Drive the paced all-ready handshake: every ready is observed by every member
/// before the next fires. Readiness no longer auto-starts, so once every member
/// is ready an explicit `StartGame` from the creator (sockets[0]) finalizes the
/// room (these rooms are `supports_authority: false`, so any member may start).
async fn finalize_room(sockets: &mut [WsStream]) {
    let member_count = sockets.len();
    for ready_index in 0..member_count - 1 {
        ready(&mut sockets[ready_index]).await;
        for socket in sockets.iter_mut() {
            await_ready_count(socket, ready_index + 1).await;
        }
    }
    ready(&mut sockets[member_count - 1]).await;
    // Pace the final ready past every member before starting.
    for socket in sockets.iter_mut() {
        await_ready_count(socket, member_count).await;
    }
    send(&mut sockets[0], &ClientMessage::StartGame).await;
}

/// Assert the exact next message is `PlayerLeft(left)`.
async fn expect_player_left(ws: &mut WsStream, left: PlayerId, who: &str) {
    next_matching_server_message_within(ws, SERVER_MESSAGE_TIMEOUT, "PlayerLeft", |message| {
        match message {
            ServerMessage::PlayerLeft { player_id, .. } => {
                assert_eq!(player_id, left, "{who} saw the wrong player leave");
                Some(())
            }
            other => panic!("{who} expected PlayerLeft, got {other:?}"),
        }
    })
    .await;
}

/// Assert the exact next message is `PlayerJoined(joined)`.
async fn expect_player_joined(ws: &mut WsStream, joined: PlayerId, who: &str) {
    next_matching_server_message_within(ws, SERVER_MESSAGE_TIMEOUT, "PlayerJoined", |message| {
        match message {
            ServerMessage::PlayerJoined { player } => {
                assert_eq!(player.id, joined, "{who} saw the wrong player join");
                Some(())
            }
            other => panic!("{who} expected PlayerJoined, got {other:?}"),
        }
    })
    .await;
}

/// Panic if a message a v2 client received is a v3-only variant.
fn forbid_v3_leakage(message: &ServerMessage, who: &str) {
    if matches!(
        message,
        ServerMessage::Signal { .. }
            | ServerMessage::NewPeer { .. }
            | ServerMessage::SessionPlan(_)
            | ServerMessage::PeerTransportStatus { .. }
    ) {
        panic!("{who}: a v2 client must never observe v3-only traffic, got {message:?}");
    }
}

/// `next_matching_server_message_within`, with every read message checked
/// against the v2-only variant set first (for pure-v2 clients).
async fn next_matching_v2_only<T>(
    ws: &mut WsStream,
    context: &str,
    who: &str,
    mut pick: impl FnMut(ServerMessage) -> Option<T>,
) -> T {
    next_matching_server_message_within(ws, SERVER_MESSAGE_TIMEOUT, context, move |message| {
        forbid_v3_leakage(&message, who);
        pick(message)
    })
    .await
}

/// Skip forward to the next frame of `expected_type` while preserving its raw
/// JSON text (same skip-until-match contract as
/// `next_matching_server_message_within`, at the raw-frame level).
async fn next_matching_raw_server_message(
    ws: &mut WsStream,
    expected_type: &str,
    context: &str,
) -> String {
    let deadline = deadline_after(SERVER_MESSAGE_TIMEOUT);
    loop {
        let frame = tokio::time::timeout_at(deadline, ws.next())
            .await
            .unwrap_or_else(|_| {
                panic!("{context}: timed out waiting for a {expected_type} text frame")
            })
            .unwrap_or_else(|| panic!("{context}: websocket stream closed"))
            .unwrap_or_else(|error| panic!("{context}: websocket error: {error}"));
        let Message::Text(text) = frame else {
            continue;
        };
        let value: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("{context}: invalid JSON frame: {error}; {text:?}"));
        let actual_type = value
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_else(|| panic!("{context}: text frame lacks a type tag: {text:?}"));
        if actual_type == expected_type {
            return text.to_string();
        }
    }
}

/// Assert the exact next protocol frame type while preserving raw JSON so v2
/// field absence can be checked before deserialization fills defaults.
async fn next_raw_server_message_of_type(
    ws: &mut WsStream,
    expected_type: &str,
    context: &str,
) -> String {
    let deadline = deadline_after(SERVER_MESSAGE_TIMEOUT);
    loop {
        let frame = tokio::time::timeout_at(deadline, ws.next())
            .await
            .unwrap_or_else(|_| {
                panic!("{context}: timed out waiting for a {expected_type} text frame")
            })
            .unwrap_or_else(|| panic!("{context}: websocket stream closed"))
            .unwrap_or_else(|error| panic!("{context}: websocket error: {error}"));
        let Message::Text(text) = frame else {
            continue;
        };
        let value: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("{context}: invalid JSON frame: {error}; {text:?}"));
        let actual_type = value
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_else(|| panic!("{context}: text frame lacks a type tag: {text:?}"));
        assert_eq!(
            actual_type, expected_type,
            "{context}: expected {expected_type}, got {actual_type}: {text}"
        );
        return text.to_string();
    }
}

/// Send one `GameData` payload and assert byte-identical relay delivery with the
/// correct `from_player`.
async fn relay_one_game_data(from: &mut WsStream, to: &mut WsStream, from_id: PlayerId, who: &str) {
    let payload = json!({ "tick": 7, "marker": format!("game-data from {from_id}") });
    send(
        from,
        &ClientMessage::GameData {
            class: None,
            key: None,
            data: payload.clone(),
        },
    )
    .await;
    next_matching_server_message_within(
        to,
        SERVER_MESSAGE_TIMEOUT,
        "relayed GameData",
        |message| match message {
            ServerMessage::GameData {
                from_player, data, ..
            } => {
                assert_eq!(from_player, from_id, "{who} saw the wrong GameData sender");
                assert_eq!(
                    data, payload,
                    "{who} GameData payload must relay byte-identically"
                );
                Some(())
            }
            other => panic!("{who} expected GameData as the next message, got {other:?}"),
        },
    )
    .await;
}

// ===========================================================================
// 1. Seat-fill admission into a RUNNING session. A joiner that did not
//    negotiate the session's sticky (topology, transport) pair is rejected at
//    the door with `ROOM_SESSION_INCOMPATIBLE` — admitting it would silently
//    split the data path: its WebSocket-relayed GameData reaches the room,
//    but the capable members' peer-to-peer traffic never reaches it, so it
//    would play on permanently divergent state (issue #421). The rejected
//    attempts change nothing for the incumbents; a session-capable joiner
//    still seat-fills with the full late-join plan refresh.
// ===========================================================================

/// Expect the next terminal join response to be a rejection with `expected`.
async fn expect_join_rejected(ws: &mut WsStream, who: &str, expected: ErrorCode) {
    next_matching_server_message_within(ws, SERVER_MESSAGE_TIMEOUT, "join rejection", |message| {
        match message {
            ServerMessage::RoomJoinFailed { error_code, .. } => {
                assert_eq!(
                    error_code.as_ref(),
                    Some(&expected),
                    "{who} must be rejected with {expected:?}"
                );
                Some(())
            }
            ServerMessage::RoomJoined(_) => {
                panic!("{who} must be rejected from a session it cannot run")
            }
            _ => None,
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn incompatible_seat_fills_of_a_running_session_are_rejected() {
    let (running_server, server) = start_server_with_session(mesh_session_config()).await;
    let addr = running_server.addr();
    let game = "interop-seat-fill-gate";

    // A room finalizes only when it is FULL and all present members ready
    // (`Room::should_enter_lobby`). Finalize a FULL 3-seat mesh+webrtc room
    // with three v3 members, then have one leave to open a seat.
    let mut peer_a = connect(addr).await;
    authenticate_v3_full(&mut peer_a).await;
    let joined_a = join_room(&mut peer_a, game, None, "PeerA", 3).await;
    let (room_code, id_a) = (joined_a.room_code, joined_a.player_id);

    let mut peer_b = connect(addr).await;
    authenticate_v3_full(&mut peer_b).await;
    let id_b = join_room(&mut peer_b, game, Some(room_code.clone()), "PeerB", 3)
        .await
        .player_id;

    let mut leaver = connect(addr).await;
    authenticate_v3_full(&mut leaver).await;
    let leaver_id = join_room(&mut leaver, game, Some(room_code.clone()), "Leaver", 3)
        .await
        .player_id;

    {
        let mut sockets = [peer_a, peer_b, leaver];
        finalize_room(&mut sockets).await;
        for (socket, who) in sockets.iter_mut().zip(["peer_a", "peer_b", "leaver"]) {
            let plan = expect_finalize_plan(socket, who).await;
            assert_eq!(plan.topology, Topology::Mesh, "{who} finalized to mesh");
            assert_eq!(plan.transport, Transport::WebRtc);
            assert_eq!(plan.peers.len(), 2, "{who} sees the other two v3 members");
        }
        [peer_a, peer_b, leaver] = sockets;
    }

    // One v3 member leaves the live session, opening a seat (a mesh departure
    // re-plans nothing for the survivors).
    send(&mut leaver, &ClientMessage::LeaveRoom).await;
    next_matching_server_message_within(
        &mut leaver,
        SERVER_MESSAGE_TIMEOUT,
        "RoomLeft",
        |message| match message {
            ServerMessage::RoomLeft => Some(()),
            other => panic!("leaver expected RoomLeft, got {other:?}"),
        },
    )
    .await;
    expect_player_left(&mut peer_a, leaver_id, "peer_a").await;
    expect_player_left(&mut peer_b, leaver_id, "peer_b").await;

    // Incompatible seat-fill #1: a pure-v2 (relay-only) client.
    let mut legacy = connect(addr).await;
    authenticate_v2(&mut legacy).await;
    send(
        &mut legacy,
        &ClientMessage::JoinRoom {
            game_name: game.to_string(),
            room_code: Some(room_code.clone()),
            player_name: "Legacy".to_string(),
            max_players: Some(3),
            supports_authority: Some(false),
            relay_transport: None,

            password: None,
            join_only: None,
        },
    )
    .await;
    expect_join_rejected(
        &mut legacy,
        "legacy (v2)",
        ErrorCode::RoomSessionIncompatible,
    )
    .await;

    // Incompatible seat-fill #2: a v3 client that is relay-only on both axes
    // (v3 version alone does not satisfy a mesh+webrtc session).
    let mut relay_only = connect(addr).await;
    authenticate_v3_relay_only(&mut relay_only).await;
    send(
        &mut relay_only,
        &ClientMessage::JoinRoom {
            game_name: game.to_string(),
            room_code: Some(room_code.clone()),
            player_name: "RelayOnly".to_string(),
            max_players: Some(3),
            supports_authority: Some(false),
            relay_transport: None,

            password: None,
            join_only: None,
        },
    )
    .await;
    expect_join_rejected(
        &mut relay_only,
        "relay-only (v3)",
        ErrorCode::RoomSessionIncompatible,
    )
    .await;

    // Neither rejection touched the running session: no PlayerJoined, no plan
    // refresh, nothing.
    expect_no_server_message_within(&mut peer_a, SILENCE_WINDOW, "peer_a through rejections").await;
    expect_no_server_message_within(&mut peer_b, SILENCE_WINDOW, "peer_b through rejections").await;

    // A session-capable v3 joiner still seat-fills normally and receives the
    // full late-join pairing.
    let mut joiner = connect(addr).await;
    authenticate_v3_full(&mut joiner).await;
    let joiner_joined = join_room(&mut joiner, game, Some(room_code), "Joiner", 3).await;
    let joiner_id = joiner_joined.player_id;
    assert_eq!(
        joiner_joined.lobby_state,
        LobbyState::Finalized,
        "a seat-filling joiner of a finalized room must see lobby_state: finalized"
    );
    let joiner_plan = expect_session_plan_strict(&mut joiner, "joiner").await;
    assert_eq!(joiner_plan.topology, Topology::Mesh);
    assert_eq!(joiner_plan.transport, Transport::WebRtc);
    let joiner_peer_ids: BTreeSet<PlayerId> = joiner_plan
        .peers
        .iter()
        .map(|peer| peer.player_id)
        .collect();
    assert_eq!(
        joiner_peer_ids,
        BTreeSet::from([id_a, id_b]),
        "the capable joiner's plan lists exactly the two incumbents"
    );

    // The incumbents observe exactly the capable joiner's membership event and
    // refreshed plans naming every member.
    for (socket, member_id, who) in [(&mut peer_a, id_a, "peer_a"), (&mut peer_b, id_b, "peer_b")] {
        expect_player_joined(socket, joiner_id, who).await;
        let plan = expect_session_plan_strict(socket, who).await;
        assert_eq!(plan.topology, Topology::Mesh);
        let expected: BTreeSet<PlayerId> = [id_a, id_b, joiner_id]
            .into_iter()
            .filter(|id| *id != member_id)
            .collect();
        let seen: BTreeSet<PlayerId> = plan.peers.iter().map(|peer| peer.player_id).collect();
        assert_eq!(
            seen, expected,
            "{who}'s refreshed plan lists the other two members"
        );
        expect_no_server_message_within(
            socket,
            SILENCE_WINDOW,
            &format!("{who} after its capable-fill refresh"),
        )
        .await;
    }

    // Both incompatible attempts were counted; the admitted fill was not.
    let transport = server.metrics().snapshot().await.transport;
    assert_eq!(
        transport.seat_fills_rejected_incompatible, 2,
        "each rejected incompatible seat-fill counts once"
    );
    assert_eq!(
        transport.mixed_path_members_observed, 0,
        "a gated room never publishes a mixed-path membership"
    );
    running_server.shutdown().await;
}

// ===========================================================================
// 2. Sticky relay floor: finalized-to-relay (v2 present at finalize), v2 leaves,
//    fresh v3-full member joins — the ladder is NOT re-run, room STAYS relay.
// ===========================================================================
#[tokio::test(flavor = "multi_thread")]
async fn sticky_relay_floor_survives_v2_leave_then_v3_full_join() {
    let (running_server, _server) = start_server_with_session(mesh_session_config()).await;
    let addr = running_server.addr();
    let game = "interop-sticky-relay";
    let legacy_who = "legacy (v2)";

    // A(v3-full) + Legacy(v2) finalize a mesh-preferring 2-seat room => relay
    // floor (a single v2 member floors the whole room; no plan is stored).
    let mut peer_a = connect(addr).await;
    authenticate_v3_full(&mut peer_a).await;
    let joined_a = join_room(&mut peer_a, game, None, "PeerA", 2).await;
    let (room_code, id_a) = (joined_a.room_code, joined_a.player_id);

    let mut legacy = connect(addr).await;
    authenticate_v2(&mut legacy).await;
    send(
        &mut legacy,
        &ClientMessage::JoinRoom {
            game_name: game.to_string(),
            room_code: Some(room_code.clone()),
            player_name: "Legacy".to_string(),
            max_players: Some(2),
            supports_authority: Some(false),
            relay_transport: None,

            password: None,
            join_only: None,
        },
    )
    .await;
    let legacy_id = next_matching_v2_only(
        &mut legacy,
        "v2 room join response",
        legacy_who,
        |message| match message {
            ServerMessage::RoomJoined(payload) => Some(payload.player_id),
            ServerMessage::RoomJoinFailed { reason, error_code } => {
                panic!("v2 room join failed: {reason} ({error_code:?})")
            }
            _ => None,
        },
    )
    .await;

    ready(&mut peer_a).await;
    await_ready_count(&mut peer_a, 1).await;
    next_matching_v2_only(
        &mut legacy,
        "v2 ready count 1",
        legacy_who,
        |message| match message {
            ServerMessage::LobbyStateChanged { ready_players, .. } if ready_players.len() == 1 => {
                Some(())
            }
            _ => None,
        },
    )
    .await;
    ready(&mut legacy).await;
    await_ready_count(&mut peer_a, 2).await;
    next_matching_v2_only(
        &mut legacy,
        "v2 ready count 2",
        legacy_who,
        |message| match message {
            ServerMessage::LobbyStateChanged { ready_players, .. } if ready_players.len() == 2 => {
                Some(())
            }
            _ => None,
        },
    )
    .await;

    // Readiness no longer auto-starts: the v3 creator sends StartGame to
    // finalize the relay-floored room.
    send(&mut peer_a, &ClientMessage::StartGame).await;

    // Both observe GameStarting; only the v3 member gets the explicit floor plan.
    next_matching_server_message_within(
        &mut peer_a,
        SERVER_MESSAGE_TIMEOUT,
        "relay-floor GameStarting",
        |message| match message {
            ServerMessage::GameStarting { .. } => Some(()),
            _ => None,
        },
    )
    .await;
    let initial_floor = expect_session_plan_strict(&mut peer_a, "peer_a").await;
    assert_relay_floor_plan(&initial_floor, "peer_a");
    next_matching_v2_only(&mut legacy, "v2 GameStarting", legacy_who, |message| {
        matches!(message, ServerMessage::GameStarting { .. }).then_some(())
    })
    .await;

    // The v2 member leaves, reopening a seat in the Finalized (relay) room.
    legacy.close(None).await.expect("close legacy socket");
    expect_player_left(&mut peer_a, legacy_id, "peer_a").await;

    // A fresh v3-FULL member fills the seat. Even though the room is now
    // all-v3-webrtc, the ladder is NOT re-run: the session stays relay (sticky).
    let mut joiner = connect(addr).await;
    authenticate_v3_full(&mut joiner).await;
    let joiner_joined = join_room(&mut joiner, game, Some(room_code), "Joiner", 2).await;
    let joiner_id = joiner_joined.player_id;
    assert_eq!(
        joiner_joined.lobby_state,
        LobbyState::Finalized,
        "a seat-filling joiner of a finalized room must see lobby_state: finalized"
    );

    // The now-all-v3 membership must not rerun the ladder. Both v3 members get
    // the authoritative relay reset derived from the absent sticky plan.
    expect_player_joined(&mut peer_a, joiner_id, "peer_a").await;
    let incumbent_floor = expect_session_plan_strict(&mut peer_a, "peer_a refresh").await;
    let joiner_floor = expect_session_plan_strict(&mut joiner, "joiner floor").await;
    assert_relay_floor_plan(&incumbent_floor, "peer_a refresh");
    assert_relay_floor_plan(&joiner_floor, "joiner floor");
    expect_no_server_message_within(&mut peer_a, SILENCE_WINDOW, "peer_a after floor refresh")
        .await;
    expect_no_server_message_within(&mut joiner, SILENCE_WINDOW, "joiner after floor plan").await;

    // The room still relays: GameData round-trips both ways over the floor.
    relay_one_game_data(&mut joiner, &mut peer_a, joiner_id, "peer_a").await;
    relay_one_game_data(&mut peer_a, &mut joiner, id_a, "joiner").await;
    running_server.shutdown().await;
}

// ===========================================================================
// 3. Capability-downgrade reconnect: the elected host of a host+webrtc session
//    reconnects as relay-only — server re-elects a capable host and the
//    downgraded client receives a plan with an EMPTY peers list.
// ===========================================================================
#[tokio::test(flavor = "multi_thread")]
async fn host_downgrade_reconnect_reelects_and_empties_downgraded_plan() {
    let (running_server, server) = start_server_with_session(host_session_config()).await;
    let addr = running_server.addr();
    let game = "interop-host-downgrade";

    // Three v3+webrtc clients finalize a host+webrtc room; the creator (earliest
    // joiner) wins the host election.
    let mut host = connect(addr).await;
    authenticate_v3_full(&mut host).await;
    let host_joined = join_room(&mut host, game, None, "Host", 3).await;
    let (room_code, host_id, room_id) = (
        host_joined.room_code,
        host_joined.player_id,
        host_joined.room_id,
    );

    let mut peer_a = connect(addr).await;
    authenticate_v3_full(&mut peer_a).await;
    let id_a = join_room(&mut peer_a, game, Some(room_code.clone()), "PeerA", 3)
        .await
        .player_id;

    let mut peer_b = connect(addr).await;
    authenticate_v3_full(&mut peer_b).await;
    let id_b = join_room(&mut peer_b, game, Some(room_code), "PeerB", 3)
        .await
        .player_id;

    {
        let mut sockets = [host, peer_a, peer_b];
        finalize_room(&mut sockets).await;
        for (socket, who) in sockets.iter_mut().zip(["host", "peer_a", "peer_b"]) {
            let plan = expect_finalize_plan(socket, who).await;
            assert_eq!(plan.topology, Topology::Host);
            assert_eq!(plan.transport, Transport::WebRtc);
            assert_eq!(
                plan.host,
                Some(host_id),
                "{who} initial plan names the creator"
            );
        }
        [host, peer_a, peer_b] = sockets;
    }

    // The new host among the remaining capable members is the earliest-joined
    // survivor: peer_a (joined before peer_b).
    let new_host_id = id_a;

    // Snapshot the host's room info, then disconnect it.
    let room = server
        .database()
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists");
    let host_info = room
        .players
        .get(&host_id)
        .cloned()
        .expect("host in room before disconnect");

    server.disconnect_client(&host_id).await;
    host.close(None).await.expect("close host socket");

    // The host departure already triggers a failover re-plan over the survivors
    // (the stored host is now missing). Drain it so the reconnect re-plan below
    // is asserted in isolation: each survivor sees PlayerLeft(host) then a fresh
    // plan naming peer_a.
    for (socket, who) in [(&mut peer_a, "peer_a"), (&mut peer_b, "peer_b")] {
        expect_player_left(socket, host_id, who).await;
        let plan = expect_session_plan_strict(socket, who).await;
        assert_eq!(
            plan.host,
            Some(new_host_id),
            "{who} departure-failover plan names the earliest-joined survivor"
        );
    }
    expect_no_server_message_within(
        &mut peer_a,
        SILENCE_WINDOW,
        "peer_a after departure failover",
    )
    .await;
    expect_no_server_message_within(
        &mut peer_b,
        SILENCE_WINDOW,
        "peer_b after departure failover",
    )
    .await;

    // Mint a reconnection token for the ex-host — obtained in-process here
    // rather than over the wire (the pattern from `v3_multipeer_e2e.rs`).
    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(host_id, room_id, false, Some(host_info), 0)
        .await;

    // The ex-host reconnects over a FRESH socket advertising RELAY-ONLY
    // capabilities (protocol 3, no webrtc). `reassign_connection` carries the
    // fresh socket's downgraded protocol onto the restored player id
    // (`src/server/connection_manager.rs:369`), so the server must honor the
    // new (downgraded) Authenticate.
    let mut reconnector = connect(addr).await;
    authenticate_v3_relay_only(&mut reconnector).await;
    send(
        &mut reconnector,
        &ClientMessage::Reconnect {
            player_id: host_id,
            room_id,
            auth_token: token,
        },
    )
    .await;

    // The reconnector receives Reconnected (restored id, still-finalized room).
    next_matching_server_message_within(
        &mut reconnector,
        SERVER_MESSAGE_TIMEOUT,
        "Reconnected",
        |message| match message {
            ServerMessage::Reconnected(payload) => {
                assert_eq!(payload.player_id, host_id, "restored player id");
                assert_eq!(payload.room_id, room_id);
                Some(())
            }
            ServerMessage::ReconnectionFailed { reason, error_code } => {
                panic!("reconnect failed: {reason} ({error_code:?})")
            }
            other => panic!("reconnector expected Reconnected, got {other:?}"),
        },
    )
    .await;

    // The downgraded reconnector is already a member, not the stored host (the
    // departure failover re-elected peer_a). The stored host (peer_a) is still
    // valid and capable, so the late-join path runs the normal branch, NOT a
    // self-heal. The reconnector is v3, so it receives a (v3-gated) late-join
    // SessionPlan describing the host+webrtc session — but with an EMPTY peers
    // list, since it can no longer run the session (relay-only).
    // RED: suspected bug — if the downgraded client is named host, kept as host,
    // or the server panics on the seated-but-incapable host, this fails.
    let downgraded_plan =
        expect_session_plan_strict(&mut reconnector, "downgraded reconnector").await;
    assert_eq!(
        downgraded_plan.topology,
        Topology::Host,
        "the sticky topology is unchanged for the downgraded member"
    );
    assert_eq!(
        downgraded_plan.transport,
        Transport::WebRtc,
        "sticky transport"
    );
    assert_eq!(
        downgraded_plan.host,
        Some(new_host_id),
        "the plan names the re-elected capable host, never the downgraded reconnector"
    );
    assert_ne!(
        downgraded_plan.host,
        Some(host_id),
        "the downgraded relay-only client must never be named host"
    );
    assert!(
        downgraded_plan.peers.is_empty(),
        "a session-incapable (relay-only) member receives an empty peers list; got {:?}",
        downgraded_plan.peers
    );

    // Each survivor receives PlayerReconnected followed by a complete plan
    // refresh. The downgraded member is omitted from both capable peer lists.
    for (socket, member_id, who) in [
        (&mut peer_a, id_a, "host (peer_a)"),
        (&mut peer_b, id_b, "peer_b"),
    ] {
        next_matching_server_message_within(
            socket,
            SERVER_MESSAGE_TIMEOUT,
            "PlayerReconnected",
            |message| match message {
                ServerMessage::PlayerReconnected { player_id, .. } => {
                    assert_eq!(player_id, host_id, "{who} saw the wrong reconnector");
                    Some(())
                }
                other => panic!("{who} expected PlayerReconnected, got {other:?}"),
            },
        )
        .await;
        let plan = expect_session_plan_strict(socket, who).await;
        assert_eq!(plan.topology, Topology::Host);
        assert_eq!(plan.transport, Transport::WebRtc);
        assert_eq!(plan.host, Some(new_host_id));
        assert!(plan.peers.iter().all(|peer| peer.player_id != host_id));
        if member_id == new_host_id {
            assert_eq!(plan.peers.len(), 1);
            assert_eq!(plan.peers[0].player_id, id_b);
            assert!(!plan.peers[0].initiate);
        } else {
            assert_eq!(plan.peers.len(), 1);
            assert_eq!(plan.peers[0].player_id, new_host_id);
            assert!(plan.peers[0].initiate);
        }
    }
    expect_no_server_message_within(
        &mut peer_a,
        SILENCE_WINDOW,
        "host (peer_a) after its reconnect refresh",
    )
    .await;
    expect_no_server_message_within(
        &mut peer_b,
        SILENCE_WINDOW,
        "peer_b after its reconnect refresh",
    )
    .await;
    expect_no_server_message_within(
        &mut reconnector,
        SILENCE_WINDOW,
        "downgraded reconnector after its empty plan",
    )
    .await;
    let _ = id_b;
    // The reconnect publication observed exactly one mixed-path member: the
    // downgraded reconnector (issue #421 observability).
    let transport = server.metrics().snapshot().await.transport;
    assert_eq!(
        transport.mixed_path_members_observed, 1,
        "the drifted reconnect must be observed exactly once"
    );
    running_server.shutdown().await;
}

// ===========================================================================
// 4. A finalized mesh member reconnects on a fresh v2 socket: the replacement
//    receives frozen v2 state and no plan; incumbents exclude it from WebRTC.
// ===========================================================================
#[tokio::test(flavor = "multi_thread")]
async fn mesh_member_reconnects_as_v2_without_plan_or_peer_leakage() {
    let (running_server, server) = start_server_with_session(mesh_session_config()).await;
    let addr = running_server.addr();
    let game = "interop-mesh-reconnect-v2";
    let legacy_who = "v2 reconnector";

    let mut peer_a = connect(addr).await;
    authenticate_v3_full(&mut peer_a).await;
    let joined_a = join_room(&mut peer_a, game, None, "PeerA", 3).await;
    let (room_code, id_a, room_id) = (joined_a.room_code, joined_a.player_id, joined_a.room_id);

    let mut peer_b = connect(addr).await;
    authenticate_v3_full(&mut peer_b).await;
    let id_b = join_room(&mut peer_b, game, Some(room_code.clone()), "PeerB", 3)
        .await
        .player_id;

    let mut departing = connect(addr).await;
    authenticate_v3_full(&mut departing).await;
    let departing_id = join_room(&mut departing, game, Some(room_code), "Departing", 3)
        .await
        .player_id;

    {
        let mut sockets = [peer_a, peer_b, departing];
        finalize_room(&mut sockets).await;
        for (socket, who) in sockets.iter_mut().zip(["peer_a", "peer_b", "departing"]) {
            let plan = expect_finalize_plan(socket, who).await;
            assert_eq!(plan.topology, Topology::Mesh, "{who} topology");
            assert_eq!(plan.transport, Transport::WebRtc, "{who} transport");
            assert_eq!(plan.host, None, "{who} mesh plan has no host");
            assert_eq!(plan.peers.len(), 2, "{who} sees both v3 peers");
        }
        [peer_a, peer_b, departing] = sockets;
    }

    let room = server
        .database()
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists");
    let departing_info = room
        .players
        .get(&departing_id)
        .cloned()
        .expect("departing member exists before disconnect");

    server.disconnect_client(&departing_id).await;
    departing.close(None).await.expect("close departing socket");
    for (socket, who) in [(&mut peer_a, "peer_a"), (&mut peer_b, "peer_b")] {
        expect_player_left(socket, departing_id, who).await;
        expect_no_server_message_within(
            socket,
            SILENCE_WINDOW,
            &format!("{who} after mesh-member departure"),
        )
        .await;
    }

    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(departing_id, room_id, false, Some(departing_info), 0)
        .await;

    let mut reconnector = connect(addr).await;
    authenticate_v2(&mut reconnector).await;
    send(
        &mut reconnector,
        &ClientMessage::Reconnect {
            player_id: departing_id,
            room_id,
            auth_token: token,
        },
    )
    .await;

    let raw = next_raw_server_message_of_type(
        &mut reconnector,
        "Reconnected",
        "raw v2 finalized-room reconnect",
    )
    .await;
    let value: serde_json::Value =
        serde_json::from_str(&raw).expect("Reconnected frame is valid JSON");
    let data = value
        .get("data")
        .and_then(serde_json::Value::as_object)
        .unwrap_or_else(|| panic!("expected a JSON object at /data: {raw}"));
    assert_eq!(
        data.get("player_id").and_then(serde_json::Value::as_str),
        Some(departing_id.to_string().as_str()),
        "the fresh v2 connection restores the original identity: {raw}"
    );
    assert_eq!(
        data.get("lobby_state").and_then(serde_json::Value::as_str),
        Some("finalized"),
        "the reconnect baseline preserves the finalized room: {raw}"
    );
    let data_keys: BTreeSet<_> = data.keys().map(String::as_str).collect();
    assert_eq!(
        data_keys,
        BTreeSet::from([
            "room_id",
            "room_code",
            "player_id",
            "game_name",
            "max_players",
            "supports_authority",
            "current_players",
            "is_authority",
            "lobby_state",
            "ready_players",
            "relay_type",
            "current_spectators",
            "missed_events",
        ]),
        "v2 Reconnected must use the exact frozen /data key set: {raw}"
    );
    let current_players = data
        .get("current_players")
        .and_then(serde_json::Value::as_array)
        .unwrap_or_else(|| panic!("expected /data/current_players array: {raw}"));
    assert_eq!(
        current_players.len(),
        3,
        "complete membership snapshot: {raw}"
    );
    let expected_player_keys =
        BTreeSet::from(["id", "name", "is_authority", "is_ready", "connected_at"]);
    for player in current_players {
        let player = player
            .as_object()
            .unwrap_or_else(|| panic!("expected PlayerInfo object: {raw}"));
        let player_keys: BTreeSet<_> = player.keys().map(String::as_str).collect();
        assert_eq!(
            player_keys, expected_player_keys,
            "v2 PlayerInfo must use the exact frozen key set: {raw}"
        );
    }

    for (socket, member_id, other_id, who) in [
        (&mut peer_a, id_a, id_b, "peer_a"),
        (&mut peer_b, id_b, id_a, "peer_b"),
    ] {
        next_matching_server_message_within(
            socket,
            SERVER_MESSAGE_TIMEOUT,
            "PlayerReconnected",
            |message| match message {
                ServerMessage::PlayerReconnected { player_id, .. } => {
                    assert_eq!(player_id, departing_id, "{who} saw the wrong reconnector");
                    Some(())
                }
                other => panic!("{who} expected PlayerReconnected, got {other:?}"),
            },
        )
        .await;
        let plan = expect_session_plan_strict(socket, who).await;
        assert_eq!(plan.topology, Topology::Mesh, "{who} sticky topology");
        assert_eq!(plan.transport, Transport::WebRtc, "{who} sticky transport");
        assert_eq!(plan.host, None, "{who} mesh plan has no host");
        assert_eq!(plan.peers.len(), 1, "{who} sees only the capable peer");
        assert_eq!(plan.peers[0].player_id, other_id, "{who} peer identity");
        assert_eq!(
            plan.peers[0].initiate,
            member_id < other_id,
            "{who} retains the deterministic mesh glare rule"
        );
        assert!(
            plan.peers.iter().all(|peer| peer.player_id != departing_id),
            "{who} must not attempt WebRTC with the v2 reconnector"
        );
    }

    // Observing both incumbent refreshes establishes that reconnect publication
    // has completed. Every socket must be quiet at that exact phase boundary:
    // incumbents receive one refresh each, and the fresh v2 generation remains
    // plan-free. The exact-next relay assertions below independently reject any
    // later duplicate or leaked message queued ahead of GameData.
    for (socket, who) in [(&mut peer_a, "peer_a"), (&mut peer_b, "peer_b")] {
        expect_no_server_message_within(
            socket,
            SILENCE_WINDOW,
            &format!("{who} after its single reconnect refresh"),
        )
        .await;
    }
    expect_no_server_message_within(
        &mut reconnector,
        SILENCE_WINDOW,
        "v2 reconnector after incumbent reconnect refreshes",
    )
    .await;

    relay_one_game_data(&mut reconnector, &mut peer_a, departing_id, "peer_a").await;
    relay_one_game_data(&mut peer_a, &mut reconnector, id_a, legacy_who).await;
    // The reconnect publication observed exactly one mixed-path member: the
    // v2 reconnector seated in the mesh+webrtc session (issue #421
    // observability).
    let transport = server.metrics().snapshot().await.transport;
    assert_eq!(
        transport.mixed_path_members_observed, 1,
        "the drifted reconnect must be observed exactly once"
    );
    running_server.shutdown().await;
}

// ===========================================================================
// 5. v2 member leaves a mixed (relay-floored) session mid-session: no replan,
//    remaining members keep relaying.
// ===========================================================================
#[tokio::test(flavor = "multi_thread")]
async fn v2_member_leaves_relay_floored_session_no_replan() {
    let (running_server, _server) = start_server_with_session(mesh_session_config()).await;
    let addr = running_server.addr();
    let game = "interop-v2-leaves-relay";
    let legacy_who = "legacy (v2)";

    // A(v3) + B(v3) + Legacy(v2) finalize a 3-seat mesh-preferring room => relay
    // floor (the single v2 member floors it).
    let mut peer_a = connect(addr).await;
    authenticate_v3_full(&mut peer_a).await;
    let joined_a = join_room(&mut peer_a, game, None, "PeerA", 3).await;
    let (room_code, id_a) = (joined_a.room_code, joined_a.player_id);

    let mut peer_b = connect(addr).await;
    authenticate_v3_full(&mut peer_b).await;
    let id_b = join_room(&mut peer_b, game, Some(room_code.clone()), "PeerB", 3)
        .await
        .player_id;

    let mut legacy = connect(addr).await;
    authenticate_v2(&mut legacy).await;
    send(
        &mut legacy,
        &ClientMessage::JoinRoom {
            game_name: game.to_string(),
            room_code: Some(room_code),
            player_name: "Legacy".to_string(),
            max_players: Some(3),
            supports_authority: Some(false),
            relay_transport: None,

            password: None,
            join_only: None,
        },
    )
    .await;
    let legacy_id = next_matching_v2_only(
        &mut legacy,
        "v2 room join response",
        legacy_who,
        |message| match message {
            ServerMessage::RoomJoined(payload) => Some(payload.player_id),
            ServerMessage::RoomJoinFailed { reason, error_code } => {
                panic!("v2 room join failed: {reason} ({error_code:?})")
            }
            _ => None,
        },
    )
    .await;

    // Paced readies (the v2 lobby updates run through the v2-only guard).
    ready(&mut peer_a).await;
    await_ready_count(&mut peer_a, 1).await;
    await_ready_count(&mut peer_b, 1).await;
    next_matching_v2_only(
        &mut legacy,
        "v2 ready count 1",
        legacy_who,
        |message| match message {
            ServerMessage::LobbyStateChanged { ready_players, .. } if ready_players.len() == 1 => {
                Some(())
            }
            _ => None,
        },
    )
    .await;
    ready(&mut peer_b).await;
    await_ready_count(&mut peer_a, 2).await;
    await_ready_count(&mut peer_b, 2).await;
    next_matching_v2_only(
        &mut legacy,
        "v2 ready count 2",
        legacy_who,
        |message| match message {
            ServerMessage::LobbyStateChanged { ready_players, .. } if ready_players.len() == 2 => {
                Some(())
            }
            _ => None,
        },
    )
    .await;
    ready(&mut legacy).await;
    await_ready_count(&mut peer_a, 3).await;
    await_ready_count(&mut peer_b, 3).await;
    next_matching_v2_only(
        &mut legacy,
        "v2 ready count 3",
        legacy_who,
        |message| match message {
            ServerMessage::LobbyStateChanged { ready_players, .. } if ready_players.len() == 3 => {
                Some(())
            }
            _ => None,
        },
    )
    .await;

    // Readiness no longer auto-starts: the v3 creator sends StartGame to
    // finalize the relay-floored session.
    send(&mut peer_a, &ClientMessage::StartGame).await;

    // Everyone gets GameStarting; each v3 member gets an explicit floor plan,
    // while the v2 member remains plan-free.
    for (ws, who) in [(&mut peer_a, "peer_a"), (&mut peer_b, "peer_b")] {
        next_matching_server_message_within(
            ws,
            SERVER_MESSAGE_TIMEOUT,
            "relay-floor GameStarting",
            |message| match message {
                ServerMessage::GameStarting { .. } => Some(()),
                _ => None,
            },
        )
        .await;
        let plan = expect_session_plan_strict(ws, who).await;
        assert_relay_floor_plan(&plan, who);
    }
    next_matching_v2_only(&mut legacy, "v2 GameStarting", legacy_who, |message| {
        matches!(message, ServerMessage::GameStarting { .. }).then_some(())
    })
    .await;

    // The v2 member leaves the live relay-floored session.
    legacy.close(None).await.expect("close legacy socket");

    // Each surviving v3 member sees PlayerLeft(legacy) and then nothing: relay
    // has no sticky host state, so a departure does not trigger another plan.
    for (socket, who) in [(&mut peer_a, "peer_a"), (&mut peer_b, "peer_b")] {
        expect_player_left(socket, legacy_id, who).await;
        expect_no_server_message_within(
            socket,
            SILENCE_WINDOW,
            &format!("{who} after a v2 member left the relay-floored session"),
        )
        .await;
    }

    // The remaining members keep relaying over the floor, both ways.
    relay_one_game_data(&mut peer_a, &mut peer_b, id_a, "peer_b").await;
    relay_one_game_data(&mut peer_b, &mut peer_a, id_b, "peer_a").await;
    running_server.shutdown().await;
}

// ===========================================================================
// 6. Session-incapable v3 member (webrtc transport but topologies=["relay"]) in
//    a mesh-preferring room: the ladder requires ALL members to support the
//    rung, so the room floors to relay (verified from `all_support`).
// ===========================================================================
#[tokio::test(flavor = "multi_thread")]
async fn non_mesh_v3_member_floors_room_to_relay() {
    let (running_server, _server) = start_server_with_session(mesh_session_config()).await;
    let addr = running_server.addr();
    let game = "interop-non-mesh-member";

    // Two mesh-capable v3 clients plus one v3 client that negotiated webrtc but
    // only the relay TOPOLOGY. `all_support(mesh, webrtc)` fails (the relay-only
    // member lacks the mesh topology), and `all_support(host, *)` fails too, so
    // the room floors to relay with an explicit v3 reset for everyone.
    let mut peer_a = connect(addr).await;
    authenticate_v3_full(&mut peer_a).await;
    let joined_a = join_room(&mut peer_a, game, None, "PeerA", 3).await;
    let (room_code, id_a) = (joined_a.room_code, joined_a.player_id);

    let mut peer_b = connect(addr).await;
    authenticate_v3_full(&mut peer_b).await;
    let id_b = join_room(&mut peer_b, game, Some(room_code.clone()), "PeerB", 3)
        .await
        .player_id;

    let mut relay_only = connect(addr).await;
    authenticate_v3_relay_topology_only(&mut relay_only).await;
    let relay_only_id = join_room(&mut relay_only, game, Some(room_code), "RelayOnly", 3)
        .await
        .player_id;

    let mut sockets = [peer_a, peer_b, relay_only];
    finalize_room(&mut sockets).await;

    // Everyone gets GameStarting and then the same no-peer relay plan. A single
    // member lacking the rung's topology floors the whole room (the real
    // `all_support` contract, not a per-member-gated mesh).
    for (socket, who) in sockets.iter_mut().zip(["peer_a", "peer_b", "relay_only"]) {
        next_matching_server_message_within(
            socket,
            SERVER_MESSAGE_TIMEOUT,
            "relay-floor GameStarting",
            |message| match message {
                ServerMessage::GameStarting { .. } => Some(()),
                ServerMessage::NewPeer { .. } => {
                    panic!("{who} must not receive a NewPeer in a relay-floored room")
                }
                _ => None,
            },
        )
        .await;
        let plan = expect_session_plan_strict(socket, who).await;
        assert_relay_floor_plan(&plan, who);
    }

    // Exactly one authoritative plan per v3 member.
    for (socket, who) in sockets.iter_mut().zip(["peer_a", "peer_b", "relay_only"]) {
        expect_no_server_message_within(
            socket,
            SILENCE_WINDOW,
            &format!("{who} after the relay floor (non-mesh member present)"),
        )
        .await;
    }

    // The room still relays game data across all three members (the floor never
    // closes): a single GameData broadcast from the non-mesh member reaches BOTH
    // v3 members byte-identically (GameData broadcasts to every other room
    // member, so this is asserted on both recipients of one send).
    let _ = (id_a, id_b);
    let [peer_a, peer_b, relay_only] = &mut sockets;
    let payload = json!({ "tick": 11, "marker": "floor-relays-all" });
    send(
        relay_only,
        &ClientMessage::GameData {
            class: None,
            key: None,
            data: payload.clone(),
        },
    )
    .await;
    for (socket, who) in [(peer_a, "peer_a"), (peer_b, "peer_b")] {
        next_matching_server_message_within(
            socket,
            SERVER_MESSAGE_TIMEOUT,
            "relayed GameData over the floor",
            |message| match message {
                ServerMessage::GameData {
                    from_player, data, ..
                } => {
                    assert_eq!(
                        from_player, relay_only_id,
                        "{who} saw the wrong GameData sender"
                    );
                    assert_eq!(data, payload, "{who} GameData must relay byte-identically");
                    Some(())
                }
                _ => None,
            },
        )
        .await;
    }
    running_server.shutdown().await;
}

/// Issue #529/#539 red-green: room snapshots must NOT carry the server-internal
/// `connected_at` join timestamp or the legacy self-declared `connection_info`
/// echo (including a credential-looking `relay.token`) to protocol-v3 peers.
/// The legacy handoff consumer is `GameStarting` (`PeerConnectionInfo`), which
/// keeps the metadata for BOTH versions. Negotiated v2 peers keep the exact
/// frozen legacy shape, which includes both fields.
///
/// Data-driven over the recipient cohort, observed through the real
/// WebSocket stack at the raw-JSON frame level:
/// 1. the joiner's own `RoomJoined` snapshot,
/// 2. the `PlayerJoined` broadcast for a later joiner,
/// 3. a later joiner's `RoomJoined` view of a member that stored a
///    `relay`-variant entry with a credential-looking token, and
/// 4. the `NewSpectatorJoined` broadcast's spectator shape.
#[tokio::test(flavor = "multi_thread")]
async fn room_snapshots_trim_peer_metadata_for_v3_and_keep_the_frozen_v2_shape() {
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Cohort {
        V2,
        V3,
    }

    let cases = [
        (Cohort::V2, "interop-snapshot-trim-v2"),
        (Cohort::V3, "interop-snapshot-trim-v3"),
    ];
    for (cohort, game) in cases {
        let (running_server, server) = start_server_with_session(mesh_session_config()).await;
        let addr = running_server.addr();

        // Expected raw key sets per cohort. `connected_at` is v2-only wire
        // metadata since issue #539 (client SDK 0.13.0+ parses the omitted
        // field tolerantly); the v3 trim also covers `connection_info`,
        // which is the one optional member field. Spectators carry no
        // optional fields on v3.
        let (expected_player_keys, expected_spectator_keys) = match cohort {
            Cohort::V2 => (
                BTreeSet::from(["id", "name", "is_authority", "is_ready", "connected_at"]),
                BTreeSet::from(["id", "name", "connected_at"]),
            ),
            Cohort::V3 => (
                BTreeSet::from(["id", "name", "is_authority", "is_ready", "epoch", "seq"]),
                BTreeSet::from(["id", "name"]),
            ),
        };
        let connect_and_authenticate = |label: &'static str| async move {
            let mut ws = connect(addr).await;
            match cohort {
                Cohort::V2 => authenticate_v2(&mut ws).await,
                Cohort::V3 => authenticate_v3_full(&mut ws).await,
            }
            (ws, label)
        };

        // Issue #525: the room-uniform spectator fan-outs carry the full
        // roster (and no count) to the frozen v2 shape, and the slim
        // delta+count shape to v3 — the join event's roster includes the
        // joiner, so the v3 count is 1.
        let expected_fan_out = match cohort {
            Cohort::V2 => (1_usize, None),
            Cohort::V3 => (0_usize, Some(1_u64)),
        };

        // 1. The observer creates the room (join_room consumes its own
        // RoomJoined frame; the cohort's RoomJoined member shape is asserted
        // from the late joiner's baseline below, which carries the same
        // roster projection).
        let (mut observer, _) = connect_and_authenticate("observer").await;
        // Five seats: observer + provider + late + chatter (replay leg) +
        // the correlated joiner.
        let joined = join_room(&mut observer, game, None, "Observer", 5).await;
        let room_code = joined.room_code;

        // 2. A member stores credential-looking legacy metadata. The Ping
        // barrier guarantees the server processed the ProvideConnectionInfo
        // before the late joiner's snapshot (same-connection messages are
        // processed in order), so the stored-metadata leg is deterministic.
        let (mut provider, _) = connect_and_authenticate("provider").await;
        join_room(&mut provider, game, Some(room_code.clone()), "Provider", 4).await;
        send(
            &mut provider,
            &ClientMessage::ProvideConnectionInfo {
                connection_info: signal_fish_server::protocol::ConnectionInfo::Relay {
                    host: "relay.example.test".to_string(),
                    port: 3478,
                    transport: signal_fish_server::protocol::RelayTransport::Auto,
                    allocation_id: "alloc-1".to_string(),
                    token: "cred-looking-secret".to_string(),
                    client_id: None,
                },
            },
        )
        .await;
        send(&mut provider, &ClientMessage::Ping).await;
        next_matching_server_message_within(
            &mut provider,
            SERVER_MESSAGE_TIMEOUT,
            "ProvideConnectionInfo processing barrier",
            |message| matches!(message, ServerMessage::Pong).then_some(()),
        )
        .await;

        // 3. A late joiner's RoomJoined must present the provider (and every
        // member) in the cohort's exact shape, and the observer must receive
        // the joiner's PlayerJoined in that shape too. The late joiner's own
        // RoomJoined is read at the RAW level (not via `join_room`, which
        // consumes the typed frame) because the member key-set contract is
        // the thing under test.
        let (mut late, _) = connect_and_authenticate("late").await;
        send(
            &mut late,
            &ClientMessage::JoinRoom {
                game_name: game.to_string(),
                room_code: Some(room_code.clone()),
                player_name: "Late".to_string(),
                max_players: Some(4),
                supports_authority: Some(false),
                relay_transport: None,

                password: None,
                join_only: None,
            },
        )
        .await;
        let raw =
            next_matching_raw_server_message(&mut late, "RoomJoined", "late joiner baseline").await;
        let value: serde_json::Value = serde_json::from_str(&raw).expect("RoomJoined is JSON");
        let room_id: PlayerId = value
            .pointer("/data/room_id")
            .and_then(serde_json::Value::as_str)
            .map(|id| id.parse().expect("room id is a UUID"))
            .expect("RoomJoined carries /data/room_id");
        let players = value
            .get("data")
            .and_then(|data| data.get("current_players"))
            .and_then(serde_json::Value::as_array)
            .expect("RoomJoined carries current_players");
        for member in players {
            let member = member.as_object().expect("snapshot member is an object");
            let keys: BTreeSet<_> = member.keys().map(String::as_str).collect();
            // `connection_info` is the one optional member field: present
            // only for members that stored legacy metadata.
            let allowed: BTreeSet<_> = expected_player_keys
                .union(&BTreeSet::from(["connection_info"]))
                .copied()
                .collect();
            assert!(
                keys.is_subset(&allowed) && keys.is_superset(&expected_player_keys),
                "{cohort:?} RoomJoined member must use the exact cohort key set \
                 (plus optional connection_info): got {keys:?} in {raw}"
            );
        }
        let provider_entry = players
            .iter()
            .find(|member| {
                member.get("name").and_then(serde_json::Value::as_str) == Some("Provider")
            })
            .expect("provider appears in the late joiner's baseline")
            .as_object()
            .expect("provider entry is an object");
        let raw = next_matching_raw_server_message(
            &mut observer,
            "PlayerJoined",
            "observer sees the late joiner",
        )
        .await;
        let value: serde_json::Value = serde_json::from_str(&raw).expect("PlayerJoined is JSON");
        let player = value
            .pointer("/data/player")
            .and_then(serde_json::Value::as_object)
            .expect("PlayerJoined carries a player object");
        let keys: BTreeSet<_> = player.keys().map(String::as_str).collect();
        assert_eq!(
            keys, expected_player_keys,
            "{cohort:?} PlayerJoined must use the exact cohort key set: {raw}"
        );

        match cohort {
            Cohort::V2 => {
                assert_eq!(
                    provider_entry
                        .get("connection_info")
                        .and_then(|info| info.get("type"))
                        .and_then(serde_json::Value::as_str),
                    Some("relay"),
                    "frozen v2 snapshot keeps the legacy connection_info echo: {raw}"
                );
                assert_eq!(
                    provider_entry
                        .get("connection_info")
                        .and_then(|info| info.get("token"))
                        .and_then(serde_json::Value::as_str),
                    Some("cred-looking-secret"),
                    "frozen v2 snapshot keeps the verbatim relay token echo: {raw}"
                );
            }
            Cohort::V3 => {
                assert!(
                    !provider_entry.contains_key("connection_info"),
                    "v3 snapshot must not echo legacy connection_info: {raw}"
                );
                let raw_text = raw.as_str();
                assert!(
                    !raw_text.contains("cred-looking-secret")
                        && !raw_text.contains("relay.example.test"),
                    "v3 snapshot must not leak the credential-looking relay entry: {raw}"
                );
                assert!(
                    !provider_entry.contains_key("connected_at"),
                    "v3 snapshot must not carry the server-internal join \
                     timestamp (issue #539): {raw}"
                );
            }
        }

        // 4. The late joiner disconnects BEFORE the spectator joins, so the
        // spectator join lands in its replay buffer.
        let late_id: PlayerId = players
            .iter()
            .find(|member| member.get("name").and_then(serde_json::Value::as_str) == Some("Late"))
            .and_then(|member| member.get("id"))
            .and_then(serde_json::Value::as_str)
            .map(|id| id.parse().expect("late joiner id is a UUID"))
            .expect("late joiner appears in its own baseline");
        let late_info = server
            .database()
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .players
            .get(&late_id)
            .cloned()
            .expect("late joiner is seated before disconnect");
        server.disconnect_client(&late_id).await;
        late.close(None).await.expect("close late socket");
        let token = server
            .reconnection_manager()
            .expect("reconnection enabled")
            .register_disconnection(late_id, room_id, false, Some(late_info), 0)
            .await;

        // 4b. A fourth member joins while `late` is disconnected, so a
        // replayed `PlayerJoined` lands in its missed_events. (By
        // construction the join-time snapshot carries no connection_info —
        // metadata arrives only after joining — so this leg pins that the
        // nested projection walk applies the exact cohort member shape and
        // corrupts nothing, including inside the correlated Reconnected
        // result.)
        let (mut chatter, _) = connect_and_authenticate("chatter").await;
        send(
            &mut chatter,
            &ClientMessage::JoinRoom {
                game_name: game.to_string(),
                room_code: Some(room_code.clone()),
                player_name: "Chatter".to_string(),
                max_players: Some(4),
                supports_authority: Some(false),
                relay_transport: None,

                password: None,
                join_only: None,
            },
        )
        .await;
        next_matching_server_message_within(
            &mut chatter,
            SERVER_MESSAGE_TIMEOUT,
            "chatter join response",
            |message| matches!(message, ServerMessage::RoomJoined(_)).then_some(()),
        )
        .await;

        // 5. A spectator joins; the players' NewSpectatorJoined broadcast
        // must use the cohort's exact spectator shape.
        let (mut spectator, _) = connect_and_authenticate("spectator").await;
        send(
            &mut spectator,
            &ClientMessage::JoinAsSpectator {
                game_name: game.to_string(),
                room_code: room_code.clone(),
                spectator_name: "Watcher".to_string(),

                password: None,
            },
        )
        .await;
        let raw = next_matching_raw_server_message(
            &mut observer,
            "NewSpectatorJoined",
            "observer sees the spectator join",
        )
        .await;
        let value: serde_json::Value =
            serde_json::from_str(&raw).expect("NewSpectatorJoined is JSON");
        let spectator_info = value
            .pointer("/data/spectator")
            .and_then(serde_json::Value::as_object)
            .expect("NewSpectatorJoined carries the spectator info");
        let keys: BTreeSet<_> = spectator_info.keys().map(String::as_str).collect();
        assert_eq!(
            keys, expected_spectator_keys,
            "{cohort:?} NewSpectatorJoined spectator must use the exact cohort key set: {raw}"
        );
        let live_roster = value
            .pointer("/data/current_spectators")
            .and_then(serde_json::Value::as_array)
            .expect("NewSpectatorJoined carries current_spectators");
        assert_eq!(
            live_roster.len(),
            expected_fan_out.0,
            "{cohort:?} NewSpectatorJoined must use the cohort roster shape: {raw}"
        );
        assert_eq!(
            value
                .pointer("/data/spectator_count")
                .and_then(serde_json::Value::as_u64),
            expected_fan_out.1,
            "{cohort:?} NewSpectatorJoined must use the cohort spectator_count shape: {raw}"
        );

        // 5a. The joining spectator's own SpectatorJoined snapshot must use
        // the cohort spectator shape for every roster entry, including its
        // own (issues #529/#539: the snapshot projection is recipient-wide,
        // not delta-only).
        let raw = next_matching_raw_server_message(
            &mut spectator,
            "SpectatorJoined",
            "spectator sees its own join snapshot",
        )
        .await;
        let value: serde_json::Value = serde_json::from_str(&raw).expect("SpectatorJoined is JSON");
        let own_roster = value
            .pointer("/data/current_spectators")
            .and_then(serde_json::Value::as_array)
            .expect("SpectatorJoined carries current_spectators");
        assert_eq!(
            own_roster.len(),
            1,
            "the join snapshot carries the joiner: {raw}"
        );
        let entry = own_roster[0]
            .as_object()
            .expect("snapshot spectator entry is an object");
        let keys: BTreeSet<_> = entry.keys().map(String::as_str).collect();
        assert_eq!(
            keys, expected_spectator_keys,
            "{cohort:?} SpectatorJoined roster must use the exact cohort key set: {raw}"
        );

        // 5a-bis. A second spectator joins; its own snapshot now carries
        // BOTH spectators in the cohort shape — the pre-existing member's
        // stored join time is trimmed for v3 exactly like the joiner's own.
        let (mut keeper, _) = connect_and_authenticate("keeper").await;
        send(
            &mut keeper,
            &ClientMessage::JoinAsSpectator {
                game_name: game.to_string(),
                room_code: room_code.clone(),
                spectator_name: "Keeper".to_string(),

                password: None,
            },
        )
        .await;
        let raw = next_matching_raw_server_message(
            &mut keeper,
            "SpectatorJoined",
            "keeper sees its own join snapshot",
        )
        .await;
        let value: serde_json::Value =
            serde_json::from_str(&raw).expect("keeper SpectatorJoined is JSON");
        let keeper_roster = value
            .pointer("/data/current_spectators")
            .and_then(serde_json::Value::as_array)
            .expect("keeper snapshot carries current_spectators");
        assert_eq!(
            keeper_roster.len(),
            2,
            "the keeper's snapshot carries both spectators: {raw}"
        );
        for member in keeper_roster {
            let member = member.as_object().expect("snapshot spectator is an object");
            let keys: BTreeSet<_> = member.keys().map(String::as_str).collect();
            assert_eq!(
                keys, expected_spectator_keys,
                "{cohort:?} SpectatorJoined roster must use the exact cohort key set: {raw}"
            );
        }

        // 5b. The first spectator leaves. The players' SpectatorDisconnected
        // broadcast must use the same cohort roster/count shape (issue
        // #525): the remaining Keeper fills the v2 roster, while the v3
        // slim shape keeps the roster empty with `spectator_count` = 1.
        send(&mut spectator, &ClientMessage::LeaveSpectator).await;
        let raw = next_matching_raw_server_message(
            &mut observer,
            "SpectatorDisconnected",
            "observer sees the spectator leave",
        )
        .await;
        let value: serde_json::Value =
            serde_json::from_str(&raw).expect("SpectatorDisconnected is JSON");
        let leave_roster = value
            .pointer("/data/current_spectators")
            .and_then(serde_json::Value::as_array)
            .expect("SpectatorDisconnected carries current_spectators");
        let expected_leave = match cohort {
            Cohort::V2 => (1_usize, None),
            Cohort::V3 => (0_usize, Some(1_u64)),
        };
        assert_eq!(
            leave_roster.len(),
            expected_leave.0,
            "{cohort:?} SpectatorDisconnected carries the post-departure roster: {raw}"
        );
        assert_eq!(
            value
                .pointer("/data/spectator_count")
                .and_then(serde_json::Value::as_u64),
            expected_leave.1,
            "{cohort:?} SpectatorDisconnected must use the cohort spectator_count shape: {raw}"
        );

        // 5c. The leaver's own SpectatorLeft acknowledgement carries the
        // remaining-spectator roster (issues #529/#539: the full-roster
        // fan-out is not slimmed, but the v2-only spectator metadata is
        // stripped for v3).
        let raw = next_matching_raw_server_message(
            &mut spectator,
            "SpectatorLeft",
            "leaver sees its own acknowledgement",
        )
        .await;
        let value: serde_json::Value = serde_json::from_str(&raw).expect("SpectatorLeft is JSON");
        let left_roster = value
            .pointer("/data/current_spectators")
            .and_then(serde_json::Value::as_array)
            .expect("SpectatorLeft carries current_spectators");
        assert_eq!(
            left_roster.len(),
            1,
            "the acknowledgement carries the remaining spectator: {raw}"
        );
        let entry = left_roster[0]
            .as_object()
            .expect("acknowledgement spectator entry is an object");
        let keys: BTreeSet<_> = entry.keys().map(String::as_str).collect();
        assert_eq!(
            keys, expected_spectator_keys,
            "{cohort:?} SpectatorLeft roster must use the exact cohort key set: {raw}"
        );
        keeper.close(None).await.expect("close keeper socket");

        // 6. A same-cohort reconnect must receive cohort-shaped snapshot
        // members AND — for v3 — a cohort-shaped nested replay event (issue
        // #529: the replay ring records the live broadcast form, so the
        // write layer must project the nested copies too).
        let (mut reconnector, _) = connect_and_authenticate("reconnector").await;
        send(
            &mut reconnector,
            &ClientMessage::Reconnect {
                player_id: late_id,
                room_id,
                auth_token: token,
            },
        )
        .await;
        let raw =
            next_matching_raw_server_message(&mut reconnector, "Reconnected", "cohort reconnect")
                .await;
        let value: serde_json::Value = serde_json::from_str(&raw).expect("Reconnected is JSON");
        let players = value
            .pointer("/data/current_players")
            .and_then(serde_json::Value::as_array)
            .expect("Reconnected carries current_players");
        for member in players {
            let member = member.as_object().expect("snapshot member is an object");
            let keys: BTreeSet<_> = member.keys().map(String::as_str).collect();
            let allowed: BTreeSet<_> = expected_player_keys
                .union(&BTreeSet::from(["connection_info"]))
                .copied()
                .collect();
            assert!(
                keys.is_subset(&allowed) && keys.is_superset(&expected_player_keys),
                "{cohort:?} Reconnected member must use the exact cohort key set \
                 (plus optional connection_info): got {keys:?} in {raw}"
            );
        }
        // The replay ring records the live broadcast form; every nested
        // replay event must use the RECIPIENT cohort's shape (frozen v2
        // keeps `connected_at`, v3 is trimmed).
        let replayed = value
            .pointer("/data/missed_events")
            .and_then(serde_json::Value::as_array)
            .expect("Reconnected carries missed_events");
        let spectator_event = replayed
            .iter()
            .find(|event| {
                event.get("type").and_then(serde_json::Value::as_str) == Some("NewSpectatorJoined")
            })
            .expect("the spectator join was replayed to the reconnecting member");
        let spectator = spectator_event
            .pointer("/data/spectator")
            .and_then(serde_json::Value::as_object)
            .expect("replayed NewSpectatorJoined carries the spectator");
        let keys: BTreeSet<_> = spectator.keys().map(String::as_str).collect();
        assert_eq!(
            keys, expected_spectator_keys,
            "{cohort:?} replayed NewSpectatorJoined must use the exact cohort \
             spectator key set: {raw}"
        );
        // Issue #525: the nested replay copy is projected to the recipient's
        // fan-out shape, exactly like the live broadcast.
        let replay_roster = spectator_event
            .pointer("/data/current_spectators")
            .and_then(serde_json::Value::as_array)
            .expect("replayed NewSpectatorJoined carries current_spectators");
        assert_eq!(
            replay_roster.len(),
            expected_fan_out.0,
            "{cohort:?} replayed NewSpectatorJoined must use the cohort roster shape: {raw}"
        );
        assert_eq!(
            spectator_event
                .pointer("/data/spectator_count")
                .and_then(serde_json::Value::as_u64),
            expected_fan_out.1,
            "{cohort:?} replayed NewSpectatorJoined must use the cohort \
             spectator_count shape: {raw}"
        );
        let replayed_join = replayed
            .iter()
            .find(|event| {
                event.get("type").and_then(serde_json::Value::as_str) == Some("PlayerJoined")
            })
            .expect("the fourth member's join was replayed to the reconnecting member");
        let replayed_player = replayed_join
            .pointer("/data/player")
            .and_then(serde_json::Value::as_object)
            .expect("replayed PlayerJoined carries the player");
        let keys: BTreeSet<_> = replayed_player.keys().map(String::as_str).collect();
        assert_eq!(
            keys, expected_player_keys,
            "{cohort:?} replayed PlayerJoined must use the exact cohort member key set: {raw}"
        );

        let raw_notification = next_matching_raw_server_message(
            &mut observer,
            "PlayerReconnected",
            "observer restores current reconnect metadata",
        )
        .await;
        let notification: serde_json::Value =
            serde_json::from_str(&raw_notification).expect("PlayerReconnected is JSON");
        let restored = notification
            .pointer("/data/player")
            .expect("successful reconnect includes current player metadata");
        let baseline_player = players
            .iter()
            .find(|player| {
                player.get("id").and_then(serde_json::Value::as_str)
                    == Some(late_id.to_string().as_str())
            })
            .expect("reconnect baseline includes the restored player");
        assert_eq!(restored, baseline_player,
            "{cohort:?} observers restore the same current metadata as the returning player: {raw_notification}");
        let restored_keys: BTreeSet<_> = restored
            .as_object()
            .expect("reconnect metadata is an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            restored_keys, expected_player_keys,
            "{cohort:?} reconnect metadata uses the recipient's version projection"
        );
        match cohort {
            Cohort::V2 => assert!(notification.pointer("/data/epoch").is_none()),
            Cohort::V3 => {
                assert_eq!(notification.pointer("/data/epoch"), restored.get("epoch"));
                assert_eq!(restored.get("seq"), Some(&json!(0)));
            }
        }

        // 7. Correlated operations (v3-only `room_operation_ids` capability)
        // nest the same snapshot payloads INSIDE the result envelope, so the
        // correlated `RoomJoined` must carry the exact v3 member shape too
        // (issue #529: the leak class applies one nesting level deeper).
        if cohort == Cohort::V3 {
            let mut correlated = connect(addr).await;
            send(
                &mut correlated,
                &ClientMessage::Authenticate {
                    app_id: APP_ID.to_string(),
                    connect_token: None,
                    sdk_version: None,
                    platform: None,
                    game_data_format: None,
                    protocol_version: Some(3),
                    supported_transports: Some(vec![Transport::Relay]),
                    supported_topologies: Some(vec![Topology::Relay]),
                    requested_capabilities: Some(vec![ROOM_OPERATION_IDS_CAPABILITY.to_string()]),
                    game_data_codecs: None,
                },
            )
            .await;
            next_matching_server_message_within(
                &mut correlated,
                SERVER_MESSAGE_TIMEOUT,
                "Authenticated",
                |message| matches!(message, ServerMessage::Authenticated { .. }).then_some(()),
            )
            .await;
            let operation_id = RoomOperationId::new_v4();
            send(
                &mut correlated,
                &ClientMessage::RoomOperation {
                    operation_id,
                    operation: Box::new(RoomOperationRequest::JoinRoom {
                        game_name: game.to_string(),
                        room_code: Some(room_code.clone()),
                        player_name: "Correlated".to_string(),
                        max_players: Some(4),
                        supports_authority: Some(false),
                        relay_transport: None,

                        password: None,
                        join_only: None,
                    }),
                },
            )
            .await;
            let raw = next_matching_raw_server_message(
                &mut correlated,
                "RoomOperationResult",
                "correlated join result",
            )
            .await;
            let value: serde_json::Value =
                serde_json::from_str(&raw).expect("RoomOperationResult is JSON");
            assert_eq!(
                value
                    .pointer("/data/operation_id")
                    .and_then(serde_json::Value::as_str),
                Some(operation_id.to_string()).as_deref(),
                "correlated result must carry the operation id: {raw}"
            );
            assert_eq!(
                value
                    .pointer("/data/result/type")
                    .and_then(serde_json::Value::as_str),
                Some("RoomJoined"),
                "correlated join must succeed: {raw}"
            );
            let players = value
                .pointer("/data/result/data/current_players")
                .and_then(serde_json::Value::as_array)
                .expect("correlated RoomJoined carries current_players");
            for member in players {
                let member = member.as_object().expect("snapshot member is an object");
                let keys: BTreeSet<_> = member.keys().map(String::as_str).collect();
                assert_eq!(
                    keys, expected_player_keys,
                    "{cohort:?} correlated RoomJoined member must use the exact cohort key \
                     set: {raw}"
                );
            }
            let joined_any = !players.is_empty();
            assert!(
                joined_any,
                "correlated RoomJoined carries the joiner: {raw}"
            );
            let raw_text = raw.as_str();
            assert!(
                !raw_text.contains("cred-looking-secret")
                    && !raw_text.contains("relay.example.test"),
                "correlated RoomJoined must not leak the credential-looking relay entry: {raw}"
            );
        }

        running_server.shutdown().await;
    }
}
