use crate::config::{
    CoordinationConfig, GameDataBytesLimits, MetricsConfig, ProtocolConfig, RelayTypeConfig,
    SessionConfig, TransportSecurityConfig, TurnConfig,
};
use crate::database::{DatabaseConfig, InMemoryDatabase};
use crate::protocol::compact::{encode_compact_client_frame, CompactClientFrame, CompactDelivery};
use crate::protocol::{
    ClientMessage, ConnectionInfo, DeliveryClass, ErrorCode, GameDataEncoding, PlayerId,
    RoomOperationRequest, ServerMessage, Topology, Transport,
};
use crate::server::{EnhancedGameServer, NegotiatedProtocol, ServerConfig};
use bytes::Bytes;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration as StdDuration;
use tokio::sync::mpsc;
use tokio::time::{advance, timeout, Duration};

async fn create_test_server() -> Arc<EnhancedGameServer> {
    create_test_server_with_config(ServerConfig {
        max_connections_per_ip: 32,
        ..ServerConfig::default()
    })
    .await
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

/// #1559: activity must wait behind the source connection transition.
#[tokio::test(start_paused = true)]
async fn routed_frame_waits_for_its_source_before_refreshing_activity() {
    let server = create_test_server().await;
    let player = uuid::Uuid::new_v4();
    let (sender, mut receiver) = mpsc::channel(16);
    server.connect_client(player, sender).await;
    let lifecycle = server.connection_manager.client_lifecycle(&player).unwrap();
    let guard = lifecycle.lock().await;
    advance(Duration::from_secs(1)).await;
    let before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
    let mut frame = Box::pin(server.handle_client_message_from_lifecycle(
        &player,
        ClientMessage::Ping,
        lifecycle.clone(),
    ));
    assert!(futures_util::poll!(&mut frame).is_pending());
    assert_eq!(
        server.metrics.heartbeat_updates.load(Ordering::Relaxed),
        before,
        "a frame waiting behind a source transition must not refresh storage"
    );
    assert_eq!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5)),
        vec![player],
        "pending source traffic cannot refresh a closing or changing connection"
    );
    drop(guard);
    frame.await;
    assert!(server
        .connection_manager
        .collect_expired_clients(StdDuration::from_millis(5))
        .is_empty());
    let response = receiver.try_recv().unwrap();
    assert!(matches!(response.as_ref(), ServerMessage::Pong));
}

#[tokio::test(start_paused = true)]
async fn routed_frame_rejects_a_source_replaced_while_waiting_for_activity() {
    let server = create_test_server().await;
    let player = uuid::Uuid::new_v4();
    let (sender, _receiver) = mpsc::channel(16);
    server.connect_client(player, sender).await;
    let lifecycle = server.connection_manager.client_lifecycle(&player).unwrap();
    let guard = lifecycle.lock().await;
    let before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
    let mut frame = Box::pin(server.handle_client_message_from_lifecycle(
        &player,
        ClientMessage::Ping,
        lifecycle.clone(),
    ));
    assert!(futures_util::poll!(&mut frame).is_pending());
    let (replacement, mut receiver) = mpsc::channel(16);
    server.connect_client(player, replacement).await;
    advance(Duration::from_secs(1)).await;
    drop(guard);
    frame.await;
    assert_eq!(
        server.metrics.heartbeat_updates.load(Ordering::Relaxed),
        before
    );
    assert_eq!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5)),
        vec![player]
    );
    let pending = receiver.try_recv();
    assert!(matches!(pending, Err(mpsc::error::TryRecvError::Empty)));
}

#[tokio::test]
async fn routed_activity_retains_the_source_gate_through_room_persistence() {
    let server = create_test_server().await;
    let player = uuid::Uuid::new_v4();
    let (sender, mut receiver) = mpsc::channel(16);
    server.connect_client(player, sender).await;
    let room = server
        .database
        .create_room(
            "activity-fence".into(),
            None,
            2,
            false,
            player,
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    server.assign_client_to_room(&player, room.id).await;
    let database = server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .unwrap();
    let storage = database.hold_room_writes_for_test().await;
    let lifecycle = server.connection_manager.client_lifecycle(&player).unwrap();
    let mut frame = Box::pin(server.handle_client_message_from_lifecycle(
        &player,
        ClientMessage::Ping,
        lifecycle.clone(),
    ));
    assert!(futures_util::poll!(&mut frame).is_pending());
    let mut transition = Box::pin(lifecycle.lock());
    assert!(
        futures_util::poll!(&mut transition).is_pending(),
        "room activity persistence must retain the source gate"
    );
    drop(transition);
    drop(storage);
    frame.await;
    let response = receiver.try_recv().unwrap();
    assert!(matches!(response.as_ref(), ServerMessage::Pong));
    assert!(futures_util::poll!(&mut Box::pin(lifecycle.lock())).is_ready());
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_websocket_control_frame_stops_waiting_to_refresh_activity() {
    let server = create_test_server().await;
    let player = uuid::Uuid::new_v4();
    let (sender, _receiver) = mpsc::channel(16);
    server.connect_client(player, sender).await;
    let lifecycle = server.connection_manager.client_lifecycle(&player).unwrap();
    let guard = lifecycle.lock().await;
    let before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
    let mut activity =
        Box::pin(server.record_transport_activity_from_lifecycle(&player, Arc::clone(&lifecycle)));
    assert!(futures_util::poll!(activity.as_mut()).is_pending());

    assert!(server
        .connection_manager
        .request_close_for(&player, crate::coordination::CloseReason::Unregistered));
    timeout(Duration::from_millis(10), activity)
        .await
        .expect("close must end the transport activity wait before admission");
    drop(guard);
    assert_eq!(
        server.metrics.heartbeat_updates.load(Ordering::Relaxed),
        before
    );
}

#[tokio::test(start_paused = true)]
async fn failed_heartbeat_persistence_retries_before_the_throttle_deadline() {
    for failed_update in ["player", "room"] {
        let server = create_test_server().await;
        let player = uuid::Uuid::new_v4();
        let (sender, _receiver) = mpsc::channel(16);
        server.connect_client(player, sender).await;
        server
            .handle_join_room(
                &player,
                "heartbeat-error".into(),
                Some("ERROR1".into()),
                "Host".into(),
                Some(2),
                Some(true),
                None,
                None,
                None,
            )
            .await;
        let room_id = server.get_client_room(&player).await.unwrap();
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .unwrap();
        database
            .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_hours(2))
            .await;
        match failed_update {
            "player" => database.fail_next_player_heartbeat_for_test(),
            "room" => database.fail_next_room_heartbeat_for_test(),
            _ => unreachable!(),
        }
        server.maybe_update_last_seen(&player).await;
        assert_eq!(server.metrics.heartbeat_updates.load(Ordering::Relaxed), 1);
        server.maybe_update_last_seen(&player).await;
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            2,
            "retry {failed_update} persistence immediately"
        );
        server.maybe_update_last_seen(&player).await;
        assert_eq!(server.metrics.heartbeat_updates.load(Ordering::Relaxed), 2);
        assert!(server
            .database
            .cleanup_expired_rooms(
                jiff::SignedDuration::from_mins(5),
                jiff::SignedDuration::from_hours(1),
                &HashSet::new(),
            )
            .await
            .unwrap()
            .is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn canceled_room_refresh_does_not_consume_the_heartbeat_window() {
    for previously_updated in [false, true] {
        let server = create_test_server().await;
        let player = uuid::Uuid::new_v4();
        let (sender, _receiver) = mpsc::channel(16);
        server.connect_client(player, sender).await;
        server
            .handle_join_room(
                &player,
                "heartbeat-retry".into(),
                Some("RETRY1".into()),
                "Host".into(),
                Some(2),
                Some(true),
                None,
                None,
                None,
            )
            .await;
        let room_id = server.get_client_room(&player).await.unwrap();
        if previously_updated {
            server.maybe_update_last_seen(&player).await;
            advance(server.config.heartbeat_throttle).await;
        }
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .unwrap();
        database
            .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_hours(2))
            .await;
        let before = server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap()
            .last_activity;
        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        let held_rooms = database.hold_room_writes_for_test().await;
        let mut refresh = Box::pin(server.maybe_update_last_seen(&player));
        assert!(futures_util::poll!(&mut refresh).is_pending());
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            updates_before + 1
        );
        drop(refresh);
        drop(held_rooms);
        server.maybe_update_last_seen(&player).await;
        let after = server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            after.last_activity > before,
            "the next frame must retry canceled room activity: previous={previously_updated}"
        );
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            updates_before + 2
        );
        server.maybe_update_last_seen(&player).await;
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            updates_before + 2,
            "successful refresh starts the throttle window"
        );
        assert!(server
            .database
            .cleanup_expired_rooms(
                jiff::SignedDuration::from_mins(5),
                jiff::SignedDuration::from_hours(1),
                &HashSet::new(),
            )
            .await
            .unwrap()
            .is_empty());
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn oversized_binary_payload_does_not_refresh_client_or_room_liveness() {
    let server = create_test_server_with_config(ServerConfig {
        heartbeat_throttle: StdDuration::ZERO,
        max_connections_per_ip: 32,
        max_message_size: 128,
        max_signal_bytes: 4,
        max_connection_info_bytes: 4,
        ..ServerConfig::default()
    })
    .await;
    let (sender, mut receiver) = mpsc::channel(4);
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:45002".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("client registration");
    let room = server
        .database
        .create_room(
            "invalid-binary-liveness".to_string(),
            Some("BINBAD".to_string()),
            2,
            true,
            player_id,
            "relay".to_string(),
            "test".to_string(),
            None,
        )
        .await
        .expect("room creation");
    server
        .connection_manager
        .assign_client_to_room(&player_id, room.id)
        .await;
    let database = server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory storage");
    database
        .backdate_room_activity_for_test(&room.id, jiff::SignedDuration::from_mins(5))
        .await;
    let room_activity_before = server
        .database
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .last_activity;

    advance(Duration::from_millis(25)).await;
    assert_eq!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5)),
        vec![player_id],
        "client should be stale before the rejected payload"
    );

    server
        .handle_game_data_binary(
            &player_id,
            GameDataEncoding::MessagePack,
            Bytes::from(vec![b'1'; 129]),
        )
        .await;

    let response = receiver.recv().await.expect("oversize error is delivered");
    assert!(matches!(
        response.as_ref(),
        ServerMessage::Error {
            error_code: Some(crate::protocol::ErrorCode::MessageTooLarge),
            ..
        }
    ));
    assert_eq!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5)),
        vec![player_id],
        "a rejected payload must not keep an inactive client alive"
    );
    let room_activity_after = server
        .database
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .last_activity;
    assert_eq!(
        room_activity_after, room_activity_before,
        "a rejected payload must not keep an inactive room alive"
    );
}

fn compact_json_payload_of_len(len: usize) -> String {
    const PREFIX: &str = "{\"d\":\"";
    const SUFFIX: &str = "\"}";
    let fill = len - PREFIX.len() - SUFFIX.len();
    format!("{PREFIX}{}{SUFFIX}", "x".repeat(fill))
}

fn negotiate_v3_compact(server: &EnhancedGameServer, player_id: &PlayerId) {
    server.set_client_protocol(
        player_id,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay],
            topologies: vec![Topology::Relay],
        },
    );
    server.set_client_compact_game_data(player_id, true);
}

async fn send_compact_json_frame(
    server: &Arc<EnhancedGameServer>,
    player_id: &PlayerId,
    payload: &str,
) {
    let mut wire = Vec::new();
    encode_compact_client_frame(
        &CompactClientFrame::Broadcast {
            encoding: GameDataEncoding::Json,
            delivery: CompactDelivery::Reliable,
            codec: None,
            payload: payload.as_bytes(),
        },
        &mut wire,
    )
    .expect("compact JSON frame encodes");
    let lifecycle = server
        .connection_manager
        .client_lifecycle(player_id)
        .expect("sender lifecycle");
    server
        .handle_compact_game_data_frame_from_lifecycle(player_id, Bytes::from(wire), lifecycle)
        .await;
}

async fn register_room_liveness_client(
    server: &Arc<EnhancedGameServer>,
    port: u16,
    game_name: &str,
    room_code: &str,
) -> (
    PlayerId,
    mpsc::Receiver<Arc<ServerMessage>>,
    crate::protocol::RoomId,
) {
    let (sender, mut receiver) = mpsc::channel(16);
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            format!("127.0.0.1:{port}").parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("client registration");
    negotiate_v3_compact(server, &player_id);
    let room = server
        .database
        .create_room(
            game_name.to_string(),
            Some(room_code.to_string()),
            2,
            true,
            player_id,
            "relay".to_string(),
            "test".to_string(),
            None,
        )
        .await
        .expect("room creation");
    server
        .connection_manager
        .assign_client_to_room(&player_id, room.id)
        .await;
    match receiver.try_recv() {
        Ok(message) => panic!("room setup must send no client response: {message:?}"),
        Err(mpsc::error::TryRecvError::Empty) => {}
        Err(mpsc::error::TryRecvError::Disconnected) => {
            panic!("room setup channel closed unexpectedly")
        }
    }
    (player_id, receiver, room.id)
}

async fn assert_room_liveness_unchanged(
    server: &Arc<EnhancedGameServer>,
    player_id: &PlayerId,
    room_id: &crate::protocol::RoomId,
    room_activity_before: jiff::Timestamp,
    updates_before: u64,
    skipped_before: u64,
    context: &str,
) {
    assert_eq!(
        server.metrics.heartbeat_updates.load(Ordering::Relaxed),
        updates_before,
        "{context}: refused frame must not attempt a last_seen update"
    );
    assert_eq!(
        server.metrics.heartbeat_skipped.load(Ordering::Relaxed),
        skipped_before,
        "{context}: refused frame must not enter the heartbeat throttle path"
    );
    assert_eq!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5)),
        vec![*player_id],
        "{context}: refused frame must not refresh client activity"
    );
    let room_activity_after = server
        .database
        .get_room_by_id(room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .last_activity;
    assert_eq!(
        room_activity_after, room_activity_before,
        "{context}: refused frame must not refresh room activity"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn json_game_data_refusals_do_not_refresh_client_or_room_liveness() {
    struct CapCase {
        name: &'static str,
        max_message_size: usize,
        limits: Option<GameDataBytesLimits>,
        cap: usize,
    }

    let cases = [
        CapCase {
            name: "absent max_game_data_bytes",
            max_message_size: 128,
            limits: None,
            cap: 128,
        },
        CapCase {
            name: "configured json cap",
            max_message_size: 512,
            limits: Some(GameDataBytesLimits {
                json: Some(64),
                ..Default::default()
            }),
            cap: 64,
        },
    ];

    for (index, case) in cases.into_iter().enumerate() {
        let server = create_test_server_with_config(ServerConfig {
            heartbeat_throttle: StdDuration::ZERO,
            max_connections_per_ip: 32,
            max_message_size: case.max_message_size,
            max_signal_bytes: 4,
            max_connection_info_bytes: 4,
            max_game_data_bytes: case.limits,
            ..ServerConfig::default()
        })
        .await;
        let (player_id, mut receiver, room_id) = register_room_liveness_client(
            &server,
            45_020 + u16::try_from(index).unwrap(),
            &format!("json-refusal-{index}"),
            &format!("JREF{index:02}"),
        )
        .await;
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .expect("test server uses in-memory storage");
        database
            .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
            .await;
        let room_activity_before = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;

        advance(Duration::from_millis(25)).await;
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![player_id],
            "{}: client should be stale before the refused frame",
            case.name
        );
        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        let skipped_before = server.metrics.heartbeat_skipped.load(Ordering::Relaxed);

        let payload = compact_json_payload_of_len(case.cap + 1);
        send_compact_json_frame(&server, &player_id, &payload).await;
        let response = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("refusal arrives before the deadline")
            .expect("response channel remains open");
        assert!(
            matches!(
                response.as_ref(),
                ServerMessage::Error {
                    error_code: Some(ErrorCode::MessageTooLarge),
                    ..
                }
            ),
            "{}: expected MESSAGE_TOO_LARGE, got {response:?}",
            case.name
        );
        assert_room_liveness_unchanged(
            &server,
            &player_id,
            &room_id,
            room_activity_before,
            updates_before,
            skipped_before,
            case.name,
        )
        .await;
    }

    let server = create_test_server_with_config(ServerConfig {
        heartbeat_throttle: StdDuration::ZERO,
        max_connections_per_ip: 32,
        max_message_size: 512,
        max_signal_bytes: 4,
        max_connection_info_bytes: 4,
        ..ServerConfig::default()
    })
    .await;
    let (player_id, mut receiver, room_id) =
        register_room_liveness_client(&server, 45_030, "invalid-class-liveness", "ICLS01").await;
    let database = server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory storage");
    database
        .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
        .await;
    let room_activity_before = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .last_activity;
    advance(Duration::from_millis(25)).await;
    assert_eq!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5)),
        vec![player_id]
    );
    let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
    let skipped_before = server.metrics.heartbeat_skipped.load(Ordering::Relaxed);
    let lifecycle = server
        .connection_manager
        .client_lifecycle(&player_id)
        .expect("sender lifecycle");

    server
        .handle_client_message_from_lifecycle(
            &player_id,
            ClientMessage::GameData {
                data: serde_json::json!({"d": 1}),
                class: Some(DeliveryClass::Latest),
                key: None,
            },
            lifecycle,
        )
        .await;

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("refusal arrives before the deadline")
        .expect("response channel remains open");
    assert!(
        matches!(
            response.as_ref(),
            ServerMessage::Error {
                error_code: Some(ErrorCode::InvalidDeliveryClass),
                ..
            }
        ),
        "expected INVALID_DELIVERY_CLASS, got {response:?}"
    );
    assert_room_liveness_unchanged(
        &server,
        &player_id,
        &room_id,
        room_activity_before,
        updates_before,
        skipped_before,
        "invalid delivery class",
    )
    .await;
}

async fn register_and_join_liveness_client(
    server: &Arc<EnhancedGameServer>,
    port: u16,
    game_name: &str,
    room_code: &str,
    player_name: &str,
) -> (
    PlayerId,
    mpsc::Receiver<Arc<ServerMessage>>,
    crate::protocol::RoomId,
) {
    let (sender, mut receiver) = mpsc::channel(32);
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            format!("127.0.0.1:{port}").parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("client registration");
    server
        .handle_join_room(
            &player_id,
            game_name.to_string(),
            Some(room_code.to_string()),
            player_name.to_string(),
            Some(2),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    loop {
        match receiver.try_recv() {
            Ok(message) if matches!(message.as_ref(), ServerMessage::RoomJoined(_)) => break,
            Ok(_) => {}
            Err(mpsc::error::TryRecvError::Empty) => {
                panic!("join completed without a RoomJoined response")
            }
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("join response channel closed unexpectedly")
            }
        }
    }
    drain_liveness_messages(&mut receiver);
    let room_id = server
        .get_client_room(&player_id)
        .await
        .expect("joined player has a room");
    (player_id, receiver, room_id)
}

fn drain_liveness_messages(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) {
    loop {
        match receiver.try_recv() {
            Ok(_) => {}
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("response channel closed while draining setup messages")
            }
        }
    }
}

fn liveness_server_config() -> ServerConfig {
    ServerConfig {
        heartbeat_throttle: StdDuration::ZERO,
        max_connections_per_ip: 32,
        max_message_size: 4_096,
        max_signal_bytes: 64,
        max_connection_info_bytes: 256,
        ..ServerConfig::default()
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn refused_text_frames_do_not_refresh_client_or_room_liveness() {
    let server = create_test_server_with_config(ServerConfig {
        heartbeat_throttle: StdDuration::ZERO,
        max_connections_per_ip: 32,
        max_message_size: 4_096,
        max_signal_bytes: 8,
        max_connection_info_bytes: 8,
        ..ServerConfig::default()
    })
    .await;
    let (player_id, mut receiver, room_id) =
        register_room_liveness_client(&server, 45_025, "text-refusal-liveness", "TREF01").await;
    let database = server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory storage");
    database
        .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
        .await;
    let room_activity_before = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .last_activity;
    advance(Duration::from_millis(25)).await;
    assert_eq!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5)),
        vec![player_id],
        "client should be stale before any refused frame"
    );
    let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
    let skipped_before = server.metrics.heartbeat_skipped.load(Ordering::Relaxed);

    let cases = [
        (
            "invalid join",
            ClientMessage::JoinRoom {
                game_name: "   ".to_string(),
                room_code: None,
                player_name: "Valid".to_string(),
                max_players: None,
                supports_authority: None,
                relay_transport: None,
                password: None,
                join_only: None,
            },
            ErrorCode::InvalidGameName,
        ),
        (
            "oversized signal",
            ClientMessage::Signal {
                to: player_id,
                generation: crate::protocol::SessionGeneration::nil(),
                signal: serde_json::json!({"data": "x".repeat(64)}),
            },
            ErrorCode::SignalTooLarge,
        ),
        (
            "invalid signal target",
            ClientMessage::Signal {
                to: PlayerId::new_v4(),
                generation: crate::protocol::SessionGeneration::nil(),
                signal: serde_json::json!(1),
            },
            ErrorCode::SignalTargetNotFound,
        ),
        (
            "capability-refused room operation",
            ClientMessage::RoomOperation {
                operation_id: uuid::Uuid::from_u128(1),
                operation: Box::new(RoomOperationRequest::LeaveRoom),
            },
            ErrorCode::InvalidInput,
        ),
        (
            "router-refused reconnect",
            ClientMessage::Reconnect {
                player_id,
                room_id,
                auth_token: "token".to_string(),
            },
            ErrorCode::ReconnectionFailed,
        ),
        (
            "oversized connection info",
            ClientMessage::ProvideConnectionInfo {
                connection_info: ConnectionInfo::WebRTC {
                    sdp: Some("x".repeat(64)),
                    ice_candidates: Vec::new(),
                },
            },
            ErrorCode::MessageTooLarge,
        ),
    ];

    for (context, message, expected_code) in cases {
        server.handle_client_message(&player_id, message).await;
        let response = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap_or_else(|_| panic!("{context}: refusal arrives before the deadline"))
            .unwrap_or_else(|| panic!("{context}: response channel remains open"));
        match response.as_ref() {
            ServerMessage::Error { error_code, .. }
            | ServerMessage::RoomJoinFailed { error_code, .. } => {
                assert_eq!(
                    *error_code,
                    Some(expected_code),
                    "{context}: unexpected refusal {response:?}"
                );
            }
            other => panic!("{context}: unexpected refusal {other:?}"),
        }
        assert_room_liveness_unchanged(
            &server,
            &player_id,
            &room_id,
            room_activity_before,
            updates_before,
            skipped_before,
            context,
        )
        .await;
    }

    // A report for a transport this connection did not negotiate is
    // refused and must not refresh liveness.
    server
        .handle_client_message(
            &player_id,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: true,
            },
        )
        .await;
    assert_room_liveness_unchanged(
        &server,
        &player_id,
        &room_id,
        room_activity_before,
        updates_before,
        skipped_before,
        "unnegotiated transport status",
    )
    .await;
    let unexpected = receiver.try_recv();
    assert!(matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn accepted_and_roomless_json_game_data_refresh_client_and_room_liveness() {
    for (index, compact) in [false, true].into_iter().enumerate() {
        let server = create_test_server_with_config(ServerConfig {
            heartbeat_throttle: StdDuration::ZERO,
            max_connections_per_ip: 32,
            max_message_size: 512,
            max_signal_bytes: 4,
            max_connection_info_bytes: 4,
            ..ServerConfig::default()
        })
        .await;
        let (player_id, mut receiver, room_id) = register_room_liveness_client(
            &server,
            45_040 + u16::try_from(index).unwrap(),
            &format!("accepted-liveness-{index}"),
            &format!("ALIV{index:02}"),
        )
        .await;
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .expect("test server uses in-memory storage");
        database
            .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
            .await;
        let room_activity_before = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        advance(Duration::from_millis(25)).await;
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![player_id]
        );
        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);

        if compact {
            send_compact_json_frame(&server, &player_id, "{\"d\":1}").await;
        } else {
            server
                .handle_client_message(
                    &player_id,
                    ClientMessage::GameData {
                        data: serde_json::json!({"d": 1}),
                        class: None,
                        key: None,
                    },
                )
                .await;
        }

        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            updates_before + 1,
            "compact={compact}: accepted frame refreshes last_seen"
        );
        assert!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5))
                .is_empty(),
            "compact={compact}: accepted frame refreshes client activity"
        );
        let room_activity_after = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        assert!(
            room_activity_after > room_activity_before,
            "compact={compact}: accepted frame refreshes room activity"
        );
        let unexpected = receiver.try_recv();
        assert!(
            matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)),
            "compact={compact}: accepted frame sends no error"
        );
    }

    let server = create_test_server_with_config(ServerConfig {
        heartbeat_throttle: StdDuration::ZERO,
        max_connections_per_ip: 32,
        max_message_size: 512,
        max_signal_bytes: 4,
        max_connection_info_bytes: 4,
        ..ServerConfig::default()
    })
    .await;
    let (sender, mut receiver) = mpsc::channel(4);
    let roomless = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:45050".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("client registration");
    negotiate_v3_compact(&server, &roomless);
    advance(Duration::from_millis(25)).await;
    assert_eq!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5)),
        vec![roomless]
    );
    let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);

    server
        .handle_client_message(
            &roomless,
            ClientMessage::GameData {
                data: serde_json::json!({"d": 1}),
                class: None,
                key: None,
            },
        )
        .await;

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("roomless refusal arrives before the deadline")
        .expect("response channel remains open");
    assert!(
        matches!(
            response.as_ref(),
            ServerMessage::Error {
                error_code: Some(ErrorCode::NotInRoom),
                ..
            }
        ),
        "expected NOT_IN_ROOM, got {response:?}"
    );
    assert_eq!(
        server.metrics.heartbeat_updates.load(Ordering::Relaxed),
        updates_before + 1,
        "valid roomless frame keeps its liveness refresh"
    );
    assert!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5))
            .is_empty(),
        "valid roomless frame refreshes client activity"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn accepted_text_frames_refresh_client_and_room_liveness() {
    let server = create_test_server_with_config(liveness_server_config()).await;
    let (sender, mut receiver) = mpsc::channel(16);
    let join_player = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:45060".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("client registration");
    advance(Duration::from_millis(25)).await;
    assert_eq!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5)),
        vec![join_player]
    );
    let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
    server
        .handle_client_message(
            &join_player,
            ClientMessage::JoinRoom {
                game_name: "accepted-join-liveness".into(),
                room_code: None,
                player_name: "Host".into(),
                max_players: Some(2),
                supports_authority: Some(false),
                relay_transport: None,
                password: None,
                join_only: None,
            },
        )
        .await;
    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("join response arrives")
        .expect("join response channel open");
    assert!(matches!(response.as_ref(), ServerMessage::RoomJoined(_)));
    assert_eq!(
        server.metrics.heartbeat_updates.load(Ordering::Relaxed),
        updates_before + 1,
        "accepted JoinRoom refreshes last_seen"
    );
    assert!(server
        .connection_manager
        .collect_expired_clients(StdDuration::from_millis(5))
        .is_empty());

    // Seated accepted frames refresh client and room liveness.
    for (index, case) in [
        "player-ready",
        "provide-info",
        "room-operation-leave",
        "transport-status",
    ]
    .into_iter()
    .enumerate()
    {
        let server = create_test_server_with_config(liveness_server_config()).await;
        let (player, mut receiver, room_id) = register_and_join_liveness_client(
            &server,
            45_061 + u16::try_from(index).unwrap(),
            case,
            "ACPT01",
            "Host",
        )
        .await;
        if case == "room-operation-leave" {
            negotiate_v3_compact(&server, &player);
            server.set_client_room_operation_ids(&player, true);
        } else if case == "transport-status" {
            server.set_client_protocol(
                &player,
                NegotiatedProtocol {
                    version: 3,
                    transports: vec![Transport::Relay, Transport::WebRtc],
                    topologies: vec![Topology::Relay, Topology::Mesh],
                },
            );
        }
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .expect("test server uses in-memory storage");
        database
            .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
            .await;
        let room_activity_before = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        advance(Duration::from_millis(25)).await;
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![player],
            "{case}: client should be stale before the accepted frame"
        );
        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        let response = match case {
            "player-ready" => {
                server
                    .handle_client_message(&player, ClientMessage::PlayerReady)
                    .await;
                Some(
                    timeout(Duration::from_secs(1), receiver.recv())
                        .await
                        .expect("ready reply arrives")
                        .expect("ready reply channel open"),
                )
            }
            "provide-info" => {
                server
                    .handle_client_message(
                        &player,
                        ClientMessage::ProvideConnectionInfo {
                            connection_info: ConnectionInfo::Direct {
                                host: "127.0.0.1".to_string(),
                                port: 7_777,
                            },
                        },
                    )
                    .await;
                let unexpected = receiver.try_recv();
                assert!(matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)));
                None
            }
            "room-operation-leave" => {
                server
                    .handle_client_message(
                        &player,
                        ClientMessage::RoomOperation {
                            operation_id: uuid::Uuid::from_u128(7),
                            operation: Box::new(RoomOperationRequest::LeaveRoom),
                        },
                    )
                    .await;
                Some(
                    timeout(Duration::from_secs(1), receiver.recv())
                        .await
                        .expect("leave result arrives")
                        .expect("leave result channel open"),
                )
            }
            "transport-status" => {
                server
                    .handle_client_message(
                        &player,
                        ClientMessage::TransportStatus {
                            transport: Transport::WebRtc,
                            connected: true,
                        },
                    )
                    .await;
                let unexpected = receiver.try_recv();
                assert!(matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)));
                None
            }
            _ => unreachable!(),
        };
        if let Some(response) = response {
            match case {
                "player-ready" => assert!(matches!(
                    response.as_ref(),
                    ServerMessage::LobbyStateChanged { .. }
                )),
                "room-operation-leave" => assert!(matches!(
                    response.as_ref(),
                    ServerMessage::RoomOperationResult { result, .. }
                        if matches!(result.as_ref(), crate::protocol::RoomOperationResult::RoomLeft)
                )),
                _ => unreachable!(),
            }
        }
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            updates_before + 1,
            "{case}: accepted frame refreshes last_seen"
        );
        assert!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5))
                .is_empty(),
            "{case}: accepted frame refreshes client activity"
        );
        let room_activity_after = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        assert!(
            room_activity_after > room_activity_before,
            "{case}: accepted frame refreshes room activity"
        );
    }

    // Accepted Signal refreshes the sender and leaves the recipient to
    // refresh on its own next frame.
    let server = create_test_server_with_config(liveness_server_config()).await;
    let (sender, mut sender_receiver, room_id) = register_and_join_liveness_client(
        &server,
        45_070,
        "accepted-signal-liveness",
        "ACPT02",
        "Host",
    )
    .await;
    let (target, mut target_receiver, _) = register_and_join_liveness_client(
        &server,
        45_071,
        "accepted-signal-liveness",
        "ACPT02",
        "Guest",
    )
    .await;
    drain_liveness_messages(&mut sender_receiver);
    drain_liveness_messages(&mut target_receiver);
    let protocol = NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::WebRtc],
        topologies: vec![Topology::Relay, Topology::Mesh],
    };
    server.set_client_protocol(&sender, protocol.clone());
    server.set_client_protocol(&target, protocol);
    let database = server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory storage");
    database
        .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
        .await;
    let room_activity_before = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .last_activity;
    advance(Duration::from_millis(25)).await;
    assert_eq!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5))
            .len(),
        2
    );
    let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
    server
        .handle_client_message(
            &sender,
            ClientMessage::Signal {
                to: target,
                generation: crate::protocol::SessionGeneration::nil(),
                signal: serde_json::json!({"Offer": "v"}),
            },
        )
        .await;
    let delivered = timeout(Duration::from_secs(1), target_receiver.recv())
        .await
        .expect("signal arrives")
        .expect("signal channel open");
    assert!(matches!(delivered.as_ref(), ServerMessage::Signal { .. }));
    assert_eq!(
        server.metrics.heartbeat_updates.load(Ordering::Relaxed),
        updates_before + 1,
        "accepted Signal refreshes last_seen"
    );
    let expired = server
        .connection_manager
        .collect_expired_clients(StdDuration::from_millis(5));
    assert!(
        !expired.contains(&sender),
        "accepted Signal refreshes sender"
    );
    let room_activity_after = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .last_activity;
    assert!(
        room_activity_after > room_activity_before,
        "accepted Signal refreshes room activity"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn accepted_spectator_leave_refreshes_client_and_room_liveness() {
    let server = create_test_server_with_config(liveness_server_config()).await;
    let (_host, mut host_receiver, room_id) =
        register_room_liveness_client(&server, 45_080, "spectator-leave-liveness", "SPLV01").await;
    let (spectator_sender, mut spectator_receiver) = mpsc::channel(16);
    let spectator = server
        .connection_manager
        .register_client(
            spectator_sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:45081".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("spectator registration");
    let database = server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory storage");
    database
        .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
        .await;
    let room_activity_before_join = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .last_activity;
    advance(Duration::from_millis(25)).await;
    assert!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5))
            .contains(&spectator),
        "spectator should be stale before the accepted JoinAsSpectator"
    );
    let updates_before_join = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
    server
        .handle_client_message(
            &spectator,
            ClientMessage::JoinAsSpectator {
                game_name: "spectator-leave-liveness".into(),
                room_code: "SPLV01".into(),
                spectator_name: "Watcher".into(),
                password: None,
            },
        )
        .await;
    let joined = timeout(Duration::from_secs(1), spectator_receiver.recv())
        .await
        .expect("spectator join reply arrives")
        .expect("spectator reply channel remains open");
    assert!(
        matches!(joined.as_ref(), ServerMessage::SpectatorJoined(_)),
        "expected SpectatorJoined, got {joined:?}"
    );
    assert_eq!(
        server.metrics.heartbeat_updates.load(Ordering::Relaxed),
        updates_before_join + 1,
        "accepted JoinAsSpectator refreshes last_seen"
    );
    assert!(
        !server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5))
            .contains(&spectator),
        "accepted JoinAsSpectator refreshes client activity"
    );
    let room_activity_after_join = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .last_activity;
    assert!(
        room_activity_after_join > room_activity_before_join,
        "accepted JoinAsSpectator refreshes room activity"
    );
    drain_liveness_messages(&mut host_receiver);
    drain_liveness_messages(&mut spectator_receiver);

    database
        .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
        .await;
    let room_activity_before = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .last_activity;
    advance(Duration::from_millis(25)).await;
    assert!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5))
            .contains(&spectator),
        "spectator should be stale before the accepted LeaveSpectator"
    );
    let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);

    server
        .handle_client_message(&spectator, ClientMessage::LeaveSpectator)
        .await;
    let left = timeout(Duration::from_secs(1), spectator_receiver.recv())
        .await
        .expect("spectator leave reply arrives")
        .expect("spectator reply channel remains open");
    assert!(
        matches!(left.as_ref(), ServerMessage::SpectatorLeft { .. }),
        "expected SpectatorLeft, got {left:?}"
    );

    assert_eq!(
        server.metrics.heartbeat_updates.load(Ordering::Relaxed),
        updates_before + 1,
        "accepted LeaveSpectator refreshes last_seen"
    );
    assert!(
        !server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5))
            .contains(&spectator),
        "accepted LeaveSpectator refreshes client activity"
    );
    let room_activity_after = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .last_activity;
    assert!(
        room_activity_after > room_activity_before,
        "accepted LeaveSpectator refreshes the departed room's activity"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn accepted_authority_and_start_game_refresh_client_and_room_liveness() {
    for (index, case) in ["authority-request", "start-game"].into_iter().enumerate() {
        let server = create_test_server_with_config(liveness_server_config()).await;
        let code = format!("AUTH{index:02}");
        let port = 45_082 + u16::try_from(index).unwrap();
        let (player, mut receiver, room_id) = if case == "authority-request" {
            register_room_liveness_client(&server, port, case, &code).await
        } else {
            let (player, mut receiver, room_id) =
                register_and_join_liveness_client(&server, port, case, &code, "Host").await;
            server
                .handle_client_message(&player, ClientMessage::PlayerReady)
                .await;
            let ready = timeout(Duration::from_secs(1), receiver.recv())
                .await
                .expect("ready reply arrives")
                .expect("ready reply channel remains open");
            assert!(
                matches!(ready.as_ref(), ServerMessage::LobbyStateChanged { .. }),
                "{case}: expected LobbyStateChanged, got {ready:?}"
            );
            drain_liveness_messages(&mut receiver);
            (player, receiver, room_id)
        };
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .expect("test server uses in-memory storage");
        database
            .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
            .await;
        let room_activity_before = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        advance(Duration::from_millis(25)).await;
        assert!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5))
                .contains(&player),
            "{case}: client should be stale before the accepted frame"
        );
        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);

        let message = if case == "authority-request" {
            ClientMessage::AuthorityRequest {
                become_authority: false,
            }
        } else {
            ClientMessage::StartGame
        };
        server.handle_client_message(&player, message).await;
        let response = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("accepted frame reply arrives")
            .expect("reply channel remains open");
        if case == "authority-request" {
            assert!(
                matches!(
                    response.as_ref(),
                    ServerMessage::AuthorityResponse { granted: true, .. }
                ),
                "{case}: expected granted AuthorityResponse, got {response:?}"
            );
        } else {
            assert!(
                matches!(response.as_ref(), ServerMessage::GameStarting { .. }),
                "{case}: expected GameStarting, got {response:?}"
            );
        }
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            updates_before + 1,
            "{case}: accepted frame refreshes last_seen"
        );
        assert!(
            !server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5))
                .contains(&player),
            "{case}: accepted frame refreshes client activity"
        );
        let room_activity_after = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        assert!(
            room_activity_after > room_activity_before,
            "{case}: accepted frame refreshes room activity"
        );
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn accepted_join_refreshes_before_peer_publication_waits() {
    let server = create_test_server_with_config(liveness_server_config()).await;
    let (peer_sender, mut peer_receiver) = mpsc::channel(4);
    let peer = server
        .connection_manager
        .register_client(
            peer_sender.clone(),
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:45090".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("peer registration");
    server
        .handle_join_room(
            &peer,
            "slow-publish-join".to_string(),
            Some("SLOW01".to_string()),
            "Peer".to_string(),
            Some(4),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    drain_liveness_messages(&mut peer_receiver);
    for _ in 0..4 {
        peer_sender
            .try_send(Arc::new(ServerMessage::Pong))
            .expect("fill the peer queue");
    }
    let (joiner_sender, mut joiner_receiver) = mpsc::channel(16);
    let joiner = server
        .connection_manager
        .register_client(
            joiner_sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:45091".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("joiner registration");
    advance(Duration::from_millis(25)).await;
    assert!(server
        .connection_manager
        .collect_expired_clients(StdDuration::from_millis(5))
        .contains(&joiner));
    let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
    let join_server = Arc::clone(&server);
    let mut join_task = tokio::spawn(async move {
        join_server
            .handle_client_message(
                &joiner,
                ClientMessage::JoinRoom {
                    game_name: "slow-publish-join".to_string(),
                    room_code: Some("SLOW01".to_string()),
                    player_name: "Joiner".to_string(),
                    max_players: Some(4),
                    supports_authority: Some(false),
                    relay_transport: None,
                    password: None,
                    join_only: None,
                },
            )
            .await;
    });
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
    .expect("join publication reaches the full peer queue");
    assert!(
        !join_task.is_finished(),
        "join waits for the full peer queue before publication finishes"
    );
    let baseline = joiner_receiver
        .try_recv()
        .expect("RoomJoined baseline was delivered");
    assert!(matches!(baseline.as_ref(), ServerMessage::RoomJoined(_)));
    assert_eq!(
        server.metrics.heartbeat_updates.load(Ordering::Relaxed),
        updates_before + 1,
        "accepted join refreshes before peer publication waits"
    );
    assert!(
        !server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5))
            .contains(&joiner),
        "accepted joiner must not look inactive while publication is blocked"
    );
    drain_liveness_messages(&mut peer_receiver);
    timeout(Duration::from_secs(1), &mut join_task)
        .await
        .expect("join completes after the peer queue frees")
        .expect("join task does not panic");
    let published = timeout(Duration::from_secs(1), peer_receiver.recv())
        .await
        .expect("peer receives PlayerJoined")
        .expect("peer channel remains open");
    assert!(matches!(
        published.as_ref(),
        ServerMessage::PlayerJoined { player } if player.id == joiner
    ));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn ping_with_exhausted_reply_budget_still_refreshes_liveness() {
    let server = create_test_server_with_config(ServerConfig {
        rate_limit_config: crate::rate_limit::RateLimitConfig {
            max_inbound_error_replies: 1,
            ..crate::rate_limit::RateLimitConfig::default()
        },
        ..liveness_server_config()
    })
    .await;
    let (player, mut receiver, room_id) = register_and_join_liveness_client(
        &server,
        45_080,
        "ping-budget-liveness",
        "PING01",
        "Host",
    )
    .await;
    let database = server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory storage");
    database
        .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
        .await;
    advance(Duration::from_millis(25)).await;
    let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
    server
        .handle_client_message(&player, ClientMessage::Ping)
        .await;
    let pong = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("first Pong arrives")
        .expect("response channel open");
    assert!(matches!(pong.as_ref(), ServerMessage::Pong));
    assert_eq!(
        server.metrics.heartbeat_updates.load(Ordering::Relaxed),
        updates_before + 1
    );

    database
        .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
        .await;
    let room_activity_before = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .last_activity;
    advance(Duration::from_millis(25)).await;
    assert_eq!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5)),
        vec![player]
    );
    let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
    server
        .handle_client_message(&player, ClientMessage::Ping)
        .await;
    let close = server
        .connection_manager
        .close_signal_for(&player)
        .expect("client close signal");
    assert_eq!(
        close.requested_reason(),
        Some(crate::coordination::CloseReason::InboundRateLimited)
    );
    assert_eq!(
        server.metrics.heartbeat_updates.load(Ordering::Relaxed),
        updates_before + 1,
        "a valid Ping with an exhausted reply budget still refreshes last_seen"
    );
    assert!(server
        .connection_manager
        .collect_expired_clients(StdDuration::from_millis(5))
        .is_empty());
    let room_activity_after = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .last_activity;
    assert!(room_activity_after > room_activity_before);
    let farewell = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("budget-exhaustion farewell arrives")
        .expect("response channel remains open");
    assert!(
        matches!(
            farewell.as_ref(),
            ServerMessage::Error {
                error_code: Some(ErrorCode::RateLimitExceeded),
                ..
            }
        ),
        "expected RATE_LIMIT_EXCEEDED farewell, got {farewell:?}"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn zero_throttle_still_suppresses_unknown_player_last_seen() {
    let server = create_test_server_with_config(ServerConfig {
        heartbeat_throttle: StdDuration::ZERO,
        max_connections_per_ip: 32,
        ..ServerConfig::default()
    })
    .await;
    let unknown_player_id = crate::protocol::PlayerId::new_v4();

    let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
    server.maybe_update_last_seen(&unknown_player_id).await;

    assert_eq!(
        updates_before,
        server.metrics.heartbeat_updates.load(Ordering::Relaxed),
        "a teardown-racing frame from an unregistered player must not fire the heartbeat update even with the throttle disabled"
    );
    assert_eq!(
        1,
        server.metrics.heartbeat_skipped.load(Ordering::Relaxed),
        "the suppressed update must count as skipped"
    );
}

// Deterministic under the paused-clock runtime: the activity reaper reads
// `tokio::time::Instant`, so `advance(..)` drives `last_ping` staleness with
// no wall-clock dependence (no `sleep`, so nothing to overshoot under load).
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn handle_ping_resets_timeout_and_replies() {
    let server = create_test_server().await;
    let (sender, mut receiver) = mpsc::channel(4);
    let addr: SocketAddr = "127.0.0.1:45000".parse().unwrap();

    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            addr,
            server.instance_id,
        )
        .await
        .expect("client registration");

    advance(Duration::from_millis(25)).await;
    let expired_before = server
        .connection_manager
        .collect_expired_clients(StdDuration::from_millis(5));
    assert_eq!(
        expired_before,
        vec![player_id],
        "player should look expired before ping"
    );

    server.handle_ping(&player_id).await;

    let msg = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("channel still open")
        .expect("message present");
    assert!(
        matches!(*msg, ServerMessage::Pong),
        "server responds with Pong"
    );

    let expired_after = server
        .connection_manager
        .collect_expired_clients(StdDuration::from_millis(5));
    assert!(
        expired_after.is_empty(),
        "ping refresh should remove player from expired set"
    );
}

#[tokio::test(start_paused = true)]
#[cfg(all(signal_fish_repository_tests, not(miri)))]
async fn routed_ping_releases_reply_route_wait_on_close() {
    check_routed_ping_with_held_route(true).await;
}

#[tokio::test(start_paused = true)]
#[cfg(all(signal_fish_repository_tests, not(miri)))]
async fn routed_ping_replies_once_when_route_reopens() {
    check_routed_ping_with_held_route(false).await;
}

#[cfg(all(signal_fish_repository_tests, not(miri)))]
async fn check_routed_ping_with_held_route(close_while_waiting: bool) {
    use crate::coordination::CloseReason;
    use crate::server::{InMemoryDistributedLock, InMemoryMessageCoordinator};

    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let server =
        super::super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
            ServerConfig::default(),
            coordinator.clone(),
            Arc::new(InMemoryDistributedLock::new()),
            Arc::new(InMemoryDatabase::new()),
        )
        .await;
    let player = uuid::Uuid::new_v4();
    let (sender, mut receiver) = mpsc::channel(4);
    server.connect_client(player, sender).await;
    let lifecycle = server.client_lifecycle(&player).expect("source lifecycle");
    let route = coordinator.local_clients.write().await;
    let ping = server.handle_client_message_from_lifecycle(
        &player,
        ClientMessage::Ping,
        lifecycle.clone(),
    );
    tokio::pin!(ping);
    assert!(futures_util::poll!(&mut ping).is_pending());
    assert!(
        timeout(Duration::from_millis(10), lifecycle.lock())
            .await
            .is_err(),
        "the Pong route wait must hold the source lifecycle"
    );

    if close_while_waiting {
        assert!(server
            .connection_manager
            .request_close_for(&player, CloseReason::Unregistered));
        timeout(Duration::from_millis(10), &mut ping)
            .await
            .expect("close must release the Pong route wait");
        drop(
            timeout(Duration::from_millis(10), lifecycle.lock())
                .await
                .expect("close must release the source lifecycle before routing resumes"),
        );
        drop(route);
    } else {
        drop(route);
        timeout(Duration::from_millis(10), &mut ping)
            .await
            .expect("live Ping must finish after routing resumes");
        let response = receiver.try_recv().expect("one Pong");
        assert!(matches!(response.as_ref(), ServerMessage::Pong));
    }
    let pending = receiver.try_recv();
    assert!(matches!(pending, Err(mpsc::error::TryRecvError::Empty)));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_pong_resets_timeout_without_application_pong() {
    let server = create_test_server().await;
    let (sender, mut receiver) = mpsc::channel(4);
    let addr: SocketAddr = "127.0.0.1:45001".parse().unwrap();
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            addr,
            server.instance_id,
        )
        .await
        .expect("client registration");

    advance(Duration::from_millis(25)).await;
    assert_eq!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5)),
        vec![player_id],
        "player should look expired before transport Pong"
    );

    server.refresh_client_activity(&player_id).await;

    assert!(
        server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5))
            .is_empty(),
        "transport Pong must refresh activity-reaper state"
    );
    match receiver.try_recv() {
        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
            panic!("transport activity test channel disconnected unexpectedly")
        }
        Ok(message) => {
            panic!("transport Pong must not generate an application response, got {message:?}")
        }
    }
}

#[tokio::test]
async fn test_spectator_activity_routes_refresh_room_through_throttle_issue_241() {
    #[derive(Clone, Copy, Debug)]
    enum ActivityRoute {
        Text,
        Binary,
        ApplicationPing,
        TransportPong,
    }

    for (index, route) in [
        ActivityRoute::Text,
        ActivityRoute::Binary,
        ActivityRoute::ApplicationPing,
        ActivityRoute::TransportPong,
    ]
    .into_iter()
    .enumerate()
    {
        let server = EnhancedGameServer::new(
            ServerConfig {
                heartbeat_throttle: StdDuration::from_secs(60),
                max_connections_per_ip: 32,
                ..ServerConfig::default()
            },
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
        .expect("failed to construct test server");
        let creator_id = crate::protocol::PlayerId::new_v4();
        let room = server
            .database
            .create_room(
                format!("spectator-heartbeat-{index}"),
                Some(format!("SPH{index:03}")),
                2,
                true,
                creator_id,
                "relay".to_string(),
                "us-east-1".to_string(),
                None,
            )
            .await
            .expect("create spectator room");
        let (sender, _receiver) = mpsc::channel(8);
        let spectator_id = server
            .connection_manager
            .register_client(
                sender,
                crate::coordination::ConnectionCloseSignal::detached(),
                format!("127.0.0.1:{}", 45_100 + index)
                    .parse()
                    .expect("test address"),
                server.instance_id,
            )
            .await
            .expect("client registration");
        server
            .spectator_service
            .join(
                &spectator_id,
                room.game_name.clone(),
                room.code.clone(),
                "Watcher".to_string(),
            )
            .await
            .expect("spectator joins");
        let before = server
            .database
            .get_room_by_id(&room.id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;

        tokio::time::sleep(Duration::from_millis(2)).await;
        match route {
            ActivityRoute::Text => {
                // A valid roomless text frame keeps its pinned liveness
                // contract; refused PlayerReady no longer refreshes (#2177).
                server
                    .handle_client_message(
                        &spectator_id,
                        ClientMessage::GameData {
                            data: serde_json::json!({"d": 1}),
                            class: None,
                            key: None,
                        },
                    )
                    .await;
            }
            ActivityRoute::Binary => {
                server
                    .handle_game_data_binary(
                        &spectator_id,
                        GameDataEncoding::MessagePack,
                        Bytes::from_static(b"binary-liveness"),
                    )
                    .await;
            }
            ActivityRoute::ApplicationPing => {
                server
                    .handle_client_message(&spectator_id, ClientMessage::Ping)
                    .await;
            }
            ActivityRoute::TransportPong => {
                server.refresh_client_activity(&spectator_id).await;
            }
        }

        let after = server
            .database
            .get_room_by_id(&room.id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        assert!(
            after > before,
            "{route:?} must refresh spectator room activity"
        );

        server.refresh_client_activity(&spectator_id).await;
        let throttled = server
            .database
            .get_room_by_id(&room.id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        assert_eq!(
            throttled, after,
            "{route:?} must establish the nonzero throttle baseline"
        );
    }
}

#[tokio::test]
async fn test_spectator_only_active_traffic_survives_inactive_gc_issue_241() {
    let server = EnhancedGameServer::new(
        ServerConfig {
            heartbeat_throttle: StdDuration::ZERO,
            max_connections_per_ip: 32,
            ..ServerConfig::default()
        },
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
    .expect("failed to construct test server");

    let mut room_ids = Vec::new();
    let mut spectator_ids = Vec::new();
    for index in 0..2 {
        let creator_id = crate::protocol::PlayerId::new_v4();
        let room = server
            .database
            .create_room(
                format!("spectator-only-gc-{index}"),
                Some(format!("SGC{index:03}")),
                2,
                true,
                creator_id,
                "relay".to_string(),
                "us-east-1".to_string(),
                None,
            )
            .await
            .expect("create spectator-only room");
        let (sender, _receiver) = mpsc::channel(8);
        let spectator_id = server
            .connection_manager
            .register_client(
                sender,
                crate::coordination::ConnectionCloseSignal::detached(),
                format!("127.0.0.1:{}", 45_200 + index)
                    .parse()
                    .expect("test address"),
                server.instance_id,
            )
            .await
            .expect("client registration");
        server
            .spectator_service
            .join(
                &spectator_id,
                room.game_name.clone(),
                room.code.clone(),
                "Watcher".to_string(),
            )
            .await
            .expect("spectator joins");
        server
            .database
            .remove_player_from_room(&room.id, &creator_id)
            .await
            .expect("creator removal succeeds");
        room_ids.push(room.id);
        spectator_ids.push(spectator_id);
    }

    let database = server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses the in-memory database");
    for room_id in &room_ids {
        database
            .backdate_room_activity_for_test(room_id, jiff::SignedDuration::from_hours(2))
            .await;
    }

    server
        .handle_client_message(&spectator_ids[0], ClientMessage::Ping)
        .await;

    let outcome = server
        .database
        .cleanup_expired_rooms(
            jiff::SignedDuration::ZERO,
            jiff::SignedDuration::from_hours(1),
            &HashSet::new(),
        )
        .await
        .expect("inactive cleanup succeeds");

    assert_eq!(outcome.inactive_rooms_cleaned, 1);
    assert!(server
        .database
        .get_room_by_id(&room_ids[0])
        .await
        .expect("active room lookup succeeds")
        .is_some());
    assert!(server
        .database
        .get_room_by_id(&room_ids[1])
        .await
        .expect("control room lookup succeeds")
        .is_none());
}
