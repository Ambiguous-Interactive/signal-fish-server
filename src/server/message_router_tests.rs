use crate::config::{
    CoordinationConfig, MetricsConfig, ProtocolConfig, RelayTypeConfig, SessionConfig,
    TransportSecurityConfig, TurnConfig,
};
use crate::database::{DatabaseConfig, InMemoryDatabase};
use crate::protocol::{
    ClientMessage, ErrorCode, PlayerId, RoomId, RoomOperationRequest, RoomOperationResult,
    ServerMessage, Topology, Transport,
};
use crate::server::{EnhancedGameServer, NegotiatedProtocol, ServerConfig, TransportStatusUpdate};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};

async fn create_test_server() -> Arc<EnhancedGameServer> {
    EnhancedGameServer::new(
        ServerConfig::default(),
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

async fn next_routed_test_message(
    receiver: &mut mpsc::Receiver<Arc<ServerMessage>>,
    context: &str,
) -> Arc<ServerMessage> {
    timeout(Duration::from_secs(1), receiver.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {context}"))
        .unwrap_or_else(|| panic!("channel closed waiting for {context}"))
}

async fn next_room_operation_result(
    receiver: &mut mpsc::Receiver<Arc<ServerMessage>>,
    operation_id: uuid::Uuid,
    context: &str,
) -> Arc<ServerMessage> {
    loop {
        let message = next_routed_test_message(receiver, context).await;
        if matches!(
            message.as_ref(),
            ServerMessage::RoomOperationResult {
                operation_id: received,
                ..
            } if *received == operation_id
        ) {
            return message;
        }
    }
}

async fn drain_until_routed_player_joined(
    receiver: &mut mpsc::Receiver<Arc<ServerMessage>>,
    player_id: PlayerId,
    context: &str,
) {
    loop {
        let message = next_routed_test_message(receiver, context).await;
        match message.as_ref() {
            ServerMessage::PlayerJoined { player } if player.id == player_id => return,
            ServerMessage::PeerTransportStatus { .. } => {
                panic!("unexpected PeerTransportStatus while waiting for {context}: {message:?}")
            }
            _ => {}
        }
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn post_handshake_authenticate_is_refused_with_invalid_input() {
    let server = create_test_server().await;
    let (sender, mut receiver) = mpsc::channel(4);
    let addr: SocketAddr = "127.0.0.1:50000".parse().unwrap();
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            addr,
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");

    server
        .handle_client_message(
            &player_id,
            ClientMessage::Authenticate {
                app_id: "ignored".to_string(),
                connect_token: None,
                sdk_version: None,
                platform: None,
                game_data_format: None,
                protocol_version: None,
                supported_transports: None,
                supported_topologies: None,
                requested_capabilities: None,
                game_data_codecs: None,
            },
        )
        .await;

    let response =
        next_routed_test_message(&mut receiver, "post-handshake authenticate refusal").await;
    assert!(
        matches!(
            response.as_ref(),
            ServerMessage::Error {
                error_code: Some(ErrorCode::InvalidInput),
                ..
            }
        ),
        "post-handshake Authenticate must return one INVALID_INPUT refusal, got {response:?}"
    );
    let trailing = receiver.try_recv();
    assert!(
        matches!(trailing, Err(mpsc::error::TryRecvError::Empty)),
        "post-handshake Authenticate must return exactly one terminal reply"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn client_protocol_round_trips_through_server() {
    let server = create_test_server().await;
    let (sender, _receiver) = mpsc::channel(4);
    let addr: SocketAddr = "127.0.0.1:50050".parse().unwrap();
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            addr,
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");

    // Defaults: pure v2, relay-only.
    assert!(!server.client_supports_v3(&player_id));
    let default_proto = server.client_protocol(&player_id);
    assert_eq!(default_proto.version, 2);
    assert!(server.client_supports_transport(&player_id, Transport::Relay));
    assert!(!server.client_supports_transport(&player_id, Transport::WebRtc));

    // After negotiating v3 + webrtc the pass-throughs reflect it.
    server.set_client_protocol(
        &player_id,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay, Transport::WebRtc],
            topologies: vec![Topology::Relay, Topology::Mesh],
        },
    );
    assert!(server.client_supports_v3(&player_id));
    assert!(server.client_supports_transport(&player_id, Transport::WebRtc));
    let proto = server.client_protocol(&player_id);
    assert_eq!(proto.version, 3);
    assert_eq!(proto.topologies, vec![Topology::Relay, Topology::Mesh]);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn duplicate_transport_status_reports_do_not_inflate_metrics() {
    let server = create_test_server().await;
    let (sender, _receiver) = mpsc::channel(4);
    let addr: SocketAddr = "127.0.0.1:50060".parse().unwrap();
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            addr,
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");

    server.set_client_protocol(
        &player_id,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay, Transport::WebRtc],
            topologies: vec![Topology::Relay, Topology::Mesh],
        },
    );

    for connected in [true, true, false, false, true] {
        server
            .handle_client_message(
                &player_id,
                ClientMessage::TransportStatus {
                    transport: Transport::WebRtc,
                    connected,
                },
            )
            .await;
    }

    assert_eq!(
        server.client_transport_status(&player_id),
        Some((Transport::WebRtc, true)),
        "the last reported transport state should remain available"
    );
    assert_eq!(
        server.metrics.p2p_established.load(Ordering::Relaxed),
        2,
        "only first connected report and the reconnect transition count as P2P events"
    );
    assert_eq!(
        server.metrics.relay_fallback.load(Ordering::Relaxed),
        1,
        "duplicate fallback reports must not inflate relay fallback events"
    );
}

/// Per-session transport attribution (issue #766) must track the server-wide
/// counters at the same seam: the same accepted report sequence yields
/// identical session deltas, and "still on the floor"
/// (`connected=true`, `transport=relay`) moves neither counter.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_reports_attribute_the_session_record_with_the_counters() {
    let server = create_test_server().await;
    let (sender, _receiver) = mpsc::channel(64);
    let addr: SocketAddr = "127.0.0.1:50064".parse().unwrap();
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            addr,
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");
    server.set_client_protocol(
        &player_id,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay, Transport::WebRtc],
            topologies: vec![Topology::Relay, Topology::Mesh],
        },
    );
    server
        .handle_join_room(
            &player_id,
            "transport-attribution".to_string(),
            Some("TSA001".to_string()),
            "player".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    let room_id = server
        .get_client_room(&player_id)
        .await
        .expect("join routes the client into a room");

    let session_record = || {
        let records = server
            .session_records()
            .expect("the in-memory backend tracks session records");
        let snapshot = records.snapshot();
        snapshot
            .active
            .iter()
            .find(|record| record.room_id == room_id)
            .cloned()
            .expect("active session record for the joined room")
    };

    // "Still on the floor" is neither a P2P establishment nor a fallback.
    server
        .handle_client_message(
            &player_id,
            ClientMessage::TransportStatus {
                transport: Transport::Relay,
                connected: true,
            },
        )
        .await;
    let record = session_record();
    assert_eq!(record.p2p_established, 0);
    assert_eq!(record.relay_fallback, 0);

    for connected in [true, true, false, false, true] {
        server
            .handle_client_message(
                &player_id,
                ClientMessage::TransportStatus {
                    transport: Transport::WebRtc,
                    connected,
                },
            )
            .await;
    }
    let record = session_record();
    // Identical deltas to the server-wide counters for the same sequence.
    assert_eq!(
        record.p2p_established,
        server.metrics.p2p_established.load(Ordering::Relaxed),
        "session and server-wide P2P counters must agree on this sequence"
    );
    assert_eq!(
        record.relay_fallback,
        server.metrics.relay_fallback.load(Ordering::Relaxed),
        "session and server-wide fallback counters must agree on this sequence"
    );
    assert_eq!(record.p2p_established, 2);
    assert_eq!(record.relay_fallback, 1);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_for_unnegotiated_transport_is_ignored() {
    let server = create_test_server().await;
    let (sender, mut receiver) = mpsc::channel(4);
    let addr: SocketAddr = "127.0.0.1:50062".parse().unwrap();
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            addr,
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");

    server.set_client_protocol(
        &player_id,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay],
            topologies: vec![Topology::Relay],
        },
    );

    server
        .handle_client_message(
            &player_id,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: true,
            },
        )
        .await;

    match timeout(Duration::from_millis(100), receiver.recv()).await {
        Err(_) => {}
        Ok(Some(message)) => {
            panic!("unnegotiated TransportStatus should not send a response, got {message:?}")
        }
        Ok(None) => panic!("channel closed while checking unnegotiated TransportStatus silence"),
    }

    assert_eq!(
        server.client_transport_status(&player_id),
        None,
        "an unnegotiated transport report must not update per-connection state"
    );
    assert_eq!(
        server.metrics.p2p_established.load(Ordering::Relaxed),
        0,
        "an unnegotiated p2p report must not move p2p_established"
    );
    assert_eq!(
        server.metrics.relay_fallback.load(Ordering::Relaxed),
        0,
        "an unnegotiated transport report must not move relay_fallback"
    );

    server
        .handle_client_message(
            &player_id,
            ClientMessage::TransportStatus {
                transport: Transport::Relay,
                connected: true,
            },
        )
        .await;

    assert_eq!(
        server.client_transport_status(&player_id),
        Some((Transport::Relay, true)),
        "a negotiated relay report should still update per-connection state"
    );

    server
        .handle_client_message(
            &player_id,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: false,
            },
        )
        .await;

    match timeout(Duration::from_millis(100), receiver.recv()).await {
        Err(_) => {}
        Ok(Some(message)) => {
            panic!("unnegotiated fallback report should not send a response, got {message:?}")
        }
        Ok(None) => panic!("channel closed while checking unnegotiated fallback silence"),
    }

    assert_eq!(
        server.client_transport_status(&player_id),
        Some((Transport::Relay, true)),
        "an unnegotiated fallback report must not replace the last valid transport state"
    );
    assert_eq!(
        server.metrics.p2p_established.load(Ordering::Relaxed),
        0,
        "an unnegotiated fallback report must not move p2p_established"
    );
    assert_eq!(
        server.metrics.relay_fallback.load(Ordering::Relaxed),
        0,
        "an unnegotiated fallback report must not move relay_fallback"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_update_results_are_distinct() {
    let server = create_test_server().await;
    let missing_player_id = PlayerId::new_v4();

    assert_eq!(
        server.set_client_transport_status(&missing_player_id, Transport::WebRtc, true),
        TransportStatusUpdate::MissingConnection
    );

    let (sender, _receiver) = mpsc::channel(4);
    let addr: SocketAddr = "127.0.0.1:50061".parse().unwrap();
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            addr,
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");

    assert_eq!(
        server.set_client_transport_status(&player_id, Transport::WebRtc, true),
        TransportStatusUpdate::UnsupportedProtocolVersion
    );

    server.set_client_protocol(
        &player_id,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay],
            topologies: vec![Topology::Relay],
        },
    );

    assert_eq!(
        server.set_client_transport_status(&player_id, Transport::WebRtc, true),
        TransportStatusUpdate::UnsupportedTransport
    );
    assert_eq!(
        server.set_client_transport_status(&player_id, Transport::Relay, true),
        TransportStatusUpdate::Changed
    );

    server.set_client_protocol(
        &player_id,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay, Transport::WebRtc],
            topologies: vec![Topology::Relay, Topology::Mesh],
        },
    );

    assert_eq!(
        server.set_client_transport_status(&player_id, Transport::WebRtc, true),
        TransportStatusUpdate::Changed
    );
    assert_eq!(
        server.set_client_transport_status(&player_id, Transport::WebRtc, true),
        TransportStatusUpdate::Duplicate
    );
    assert_eq!(
        server.set_client_transport_status(&player_id, Transport::WebRtc, false),
        TransportStatusUpdate::Changed
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_dedup_is_scoped_to_membership_generation() {
    let server = create_test_server().await;
    let (sender, _receiver) = mpsc::channel(4);
    let addr: SocketAddr = "127.0.0.1:50063".parse().unwrap();
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            addr,
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");
    server.set_client_protocol(
        &player_id,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay, Transport::WebRtc],
            topologies: vec![Topology::Relay, Topology::Mesh],
        },
    );

    let status = (Transport::WebRtc, true);
    assert_eq!(
        server.set_client_transport_status(&player_id, status.0, status.1),
        TransportStatusUpdate::Changed
    );
    assert_eq!(
        server.set_client_transport_status(&player_id, status.0, status.1),
        TransportStatusUpdate::Duplicate,
        "same-generation duplicate must remain suppressed"
    );

    let room_a = RoomId::new_v4();
    let (_, prepared_stamp) = server
        .connection_manager
        .prepare_client_to_room(&player_id, room_a)
        .expect("prepare room A membership");
    assert_eq!(
        server.client_transport_status(&player_id),
        None,
        "a prepared membership must not expose the prior generation's status"
    );
    server
        .connection_manager
        .rollback_prepared_room_assignment(&player_id, room_a, prepared_stamp.epoch)
        .expect("roll back unpublished room A membership");
    assert_eq!(
        server.client_transport_status(&player_id),
        Some(status),
        "a failed prepared membership must restore the prior dedup generation"
    );
    assert_eq!(
        server.set_client_transport_status(&player_id, status.0, status.1),
        TransportStatusUpdate::Duplicate
    );

    server
        .connection_manager
        .assign_client_to_room(&player_id, room_a)
        .await;
    assert_eq!(
        server.set_client_transport_status(&player_id, status.0, status.1),
        TransportStatusUpdate::Changed,
        "room A's first report must be fresh"
    );
    assert_eq!(
        server.set_client_transport_status(&player_id, status.0, status.1),
        TransportStatusUpdate::Duplicate
    );

    server
        .connection_manager
        .clear_room_assignment(&player_id)
        .expect("leave room A");
    assert_eq!(server.client_transport_status(&player_id), None);
    assert_eq!(
        server.set_client_transport_status(&player_id, status.0, status.1),
        TransportStatusUpdate::Changed,
        "roomless membership generation starts with no dedup baseline"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore)]
async fn transport_status_delivery_does_not_block_concurrent_leave() {
    let server = create_test_server().await;
    let protocol = NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::WebRtc],
        topologies: vec![Topology::Relay, Topology::Mesh],
    };

    let (observer_sender, mut observer_rx) = mpsc::channel(16);
    let observer = server
        .connection_manager
        .register_client(
            observer_sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:50064".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("observer registration succeeds");
    server.set_client_protocol(&observer, protocol.clone());
    server
        .handle_client_message(
            &observer,
            ClientMessage::JoinRoom {
                game_name: "transport-ordering".to_string(),
                room_code: None,
                player_name: "Observer".to_string(),
                max_players: Some(3),
                supports_authority: Some(false),
                relay_transport: None,

                password: None,
                join_only: None,
            },
        )
        .await;
    let room_code = match next_routed_test_message(&mut observer_rx, "observer RoomJoined")
        .await
        .as_ref()
    {
        ServerMessage::RoomJoined(payload) => payload.room_code.clone(),
        message => panic!("expected observer RoomJoined, got {message:?}"),
    };

    let (reporter_sender, mut reporter_rx) = mpsc::channel(16);
    let reporter = server
        .connection_manager
        .register_client(
            reporter_sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:50065".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("reporter registration succeeds");
    server.set_client_protocol(&reporter, protocol);
    let join_message = || ClientMessage::JoinRoom {
        game_name: "transport-ordering".to_string(),
        room_code: Some(room_code.clone()),
        player_name: "Reporter".to_string(),
        max_players: Some(3),
        supports_authority: Some(false),
        relay_transport: None,

        password: None,
        join_only: None,
    };
    server
        .handle_client_message(&reporter, join_message())
        .await;
    assert!(matches!(
        next_routed_test_message(&mut reporter_rx, "reporter RoomJoined")
            .await
            .as_ref(),
        ServerMessage::RoomJoined(_)
    ));
    drain_until_routed_player_joined(&mut observer_rx, reporter, "observer PlayerJoined").await;
    server
        .handle_client_message(
            &reporter,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: true,
            },
        )
        .await;
    assert!(matches!(
        next_routed_test_message(&mut observer_rx, "initial PeerTransportStatus").await.as_ref(),
        ServerMessage::PeerTransportStatus { peer_id, connected: true, .. } if *peer_id == reporter
    ));

    // Status is informational. Its slow delivery must not hold the room gate
    // or delay a concurrent leave, even if delivery finishes later.
    let pause = super::message_router::arm_transport_status_delivery_pause(reporter);
    let status_server = Arc::clone(&server);
    let status_task = tokio::spawn(async move {
        status_server
            .handle_client_message(
                &reporter,
                ClientMessage::TransportStatus {
                    transport: Transport::WebRtc,
                    connected: false,
                },
            )
            .await;
    });
    timeout(Duration::from_secs(1), pause.reached.notified())
        .await
        .expect("status reaches the delivery pause");
    let leave_server = Arc::clone(&server);
    let mut leave_task = tokio::spawn(async move {
        leave_server
            .handle_client_message(&reporter, ClientMessage::LeaveRoom)
            .await;
    });
    timeout(Duration::from_secs(1), &mut leave_task)
        .await
        .expect("leave must not wait for status delivery")
        .expect("leave task completes");
    assert!(matches!(
        next_routed_test_message(&mut observer_rx, "PlayerLeft during paused status")
            .await
            .as_ref(),
        ServerMessage::PlayerLeft { player_id, .. } if *player_id == reporter
    ));
    server
        .handle_client_message(&reporter, join_message())
        .await;
    assert!(matches!(
        next_routed_test_message(&mut reporter_rx, "RoomLeft after paused status")
            .await
            .as_ref(),
        ServerMessage::RoomLeft
    ));
    assert!(matches!(
        next_routed_test_message(&mut reporter_rx, "rejoined RoomJoined")
            .await
            .as_ref(),
        ServerMessage::RoomJoined(_)
    ));
    drain_until_routed_player_joined(&mut observer_rx, reporter, "rejoined PlayerJoined").await;
    let fanouts_before_stale_delivery = server
        .metrics
        .transport_status_fanout
        .load(Ordering::Relaxed);
    pause.release.notify_one();
    status_task.await.expect("status task completes");
    super::message_router::disarm_transport_status_delivery_pause(&reporter);
    let observer_outcome = observer_rx.try_recv();
    assert!(
        matches!(observer_outcome, Err(mpsc::error::TryRecvError::Empty)),
        "old status reached the new seat or observer disconnected"
    );
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        fanouts_before_stale_delivery,
        "canceled delivery is not a fan-out"
    );
}

// Issue #826: a reconnect may replace a recipient after its capability check.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn transport_status_rechecks_recipient_protocol_after_reconnect() {
    for replacement_version in [2, 3] {
        let server = create_test_server().await;
        let mut members = Vec::new();
        let mut room_code = None;
        for name in ["observer", "reporter"] {
            let (player, mut receiver) = register_router_test_client(&server).await;
            server.set_client_protocol(
                &player,
                NegotiatedProtocol {
                    version: 3,
                    transports: vec![Transport::Relay, Transport::WebRtc],
                    topologies: vec![Topology::Relay, Topology::Mesh],
                },
            );
            server
                .handle_client_message(
                    &player,
                    ClientMessage::JoinRoom {
                        game_name: "recipient-protocol".into(),
                        room_code: room_code.clone(),
                        player_name: name.into(),
                        max_players: Some(2),
                        supports_authority: Some(false),
                        relay_transport: None,
                        password: None,
                        join_only: None,
                    },
                )
                .await;
            let joined = next_routed_test_message(&mut receiver, "RoomJoined").await;
            let ServerMessage::RoomJoined(payload) = joined.as_ref() else {
                panic!("expected RoomJoined: {joined:?}");
            };
            room_code = Some(payload.room_code.clone());
            members.push((
                player,
                receiver,
                payload.reconnection_token.clone().unwrap(),
            ));
        }
        let (reporter, _reporter_rx, _) = members.pop().unwrap();
        let (observer, mut observer_rx, token) = members.pop().unwrap();
        drain_until_routed_player_joined(&mut observer_rx, reporter, "reporter join").await;
        let room_id = server.get_client_room(&observer).await.unwrap();
        let pause = super::message_router::arm_transport_status_delivery_pause(reporter);
        let status_server = Arc::clone(&server);
        let status_task = tokio::spawn(async move {
            status_server
                .handle_client_message(
                    &reporter,
                    ClientMessage::TransportStatus {
                        transport: Transport::WebRtc,
                        connected: true,
                    },
                )
                .await;
        });
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .unwrap();
        // Exercise the real disconnect and reconnect transactions while status
        // delivery is between the capability check and recipient lookup.
        server.unregister_client(&observer).await;
        let (replacement, mut replacement_rx) = register_router_test_client(&server).await;
        server.set_client_protocol(
            &replacement,
            NegotiatedProtocol {
                version: replacement_version,
                transports: vec![Transport::Relay],
                topologies: vec![Topology::Relay],
            },
        );
        assert!(
            server
                .handle_reconnect(&replacement, &observer, &room_id, &token)
                .await
        );
        assert!(matches!(
            next_routed_test_message(&mut replacement_rx, "Reconnected")
                .await
                .as_ref(),
            ServerMessage::Reconnected(_)
        ));
        pause.release.notify_one();
        status_task.await.unwrap();
        super::message_router::disarm_transport_status_delivery_pause(&reporter);
        if replacement_version == 3 {
            assert!(
                matches!(next_routed_test_message(&mut replacement_rx, "PeerTransportStatus").await.as_ref(),
                ServerMessage::PeerTransportStatus { peer_id, .. } if *peer_id == reporter)
            );
        } else {
            let outcome = replacement_rx.try_recv();
            assert!(
                matches!(outcome, Err(mpsc::error::TryRecvError::Empty)),
                "v2 replacement must not receive a v3-only transport status: {outcome:?}"
            );
        }
        assert_eq!(
            server
                .metrics
                .transport_status_fanout
                .load(Ordering::Relaxed),
            u64::from(replacement_version == 3)
        );
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn pending_transport_report_stops_when_reporter_is_evicted() {
    assert_evicted_reporter_status_is_canceled(false).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_transport_report_stops_waiting_to_refresh_activity() {
    let server = create_test_server().await;
    let (reporter, _receiver) = register_router_test_client(&server).await;
    let lifecycle = server.client_lifecycle(&reporter).unwrap();
    let guard = lifecycle.lock().await;
    let mut pending = Box::pin(server.handle_client_message_from_lifecycle(
        &reporter,
        ClientMessage::TransportStatus {
            transport: Transport::WebRtc,
            connected: true,
        },
        Arc::clone(&lifecycle),
    ));
    assert!(futures_util::poll!(pending.as_mut()).is_pending());

    assert!(server
        .connection_manager
        .request_close_for(&reporter, crate::coordination::CloseReason::Unregistered));
    timeout(Duration::from_millis(10), pending)
        .await
        .expect("close must finish the report before the activity gate opens");
    drop(guard);
    assert_eq!(server.client_transport_status(&reporter), None);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_transport_report_releases_lifecycle_during_activity_write() {
    let server = create_test_server().await;
    let (reporter, _receiver) = register_router_test_client(&server).await;
    server.set_client_protocol(
        &reporter,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay, Transport::WebRtc],
            topologies: vec![Topology::Relay, Topology::Mesh],
        },
    );
    let room = server
        .database
        .create_room(
            "closing-report".into(),
            None,
            2,
            false,
            reporter,
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    server.assign_client_to_room(&reporter, room.id).await;
    let database = server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .unwrap();
    let storage = database.hold_room_writes_for_test().await;
    let lifecycle = server.client_lifecycle(&reporter).unwrap();
    let mut pending = Box::pin(server.handle_client_message_from_lifecycle(
        &reporter,
        ClientMessage::TransportStatus {
            transport: Transport::WebRtc,
            connected: true,
        },
        Arc::clone(&lifecycle),
    ));
    assert!(futures_util::poll!(pending.as_mut()).is_pending());
    // The report transaction is an owned task; let it reach the pending
    // activity write and hold the source lifecycle gate.
    tokio::task::yield_now().await;
    assert!(futures_util::poll!(pending.as_mut()).is_pending());
    let mut teardown = Box::pin(lifecycle.lock());
    assert!(futures_util::poll!(teardown.as_mut()).is_pending());

    assert!(server
        .connection_manager
        .request_close_for(&reporter, crate::coordination::CloseReason::Unregistered));
    let bound = Duration::from_millis(10);
    timeout(bound, pending)
        .await
        .expect("close must interrupt the pending activity refresh");
    let _guard = timeout(bound, teardown)
        .await
        .expect("teardown must acquire the lifecycle while storage stays held");
    drop(storage);
    assert_eq!(server.client_transport_status(&reporter), None);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_transport_report_stops_waiting_for_report_order() {
    assert_pending_transport_report_admission(false, true).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_transport_report_stops_waiting_for_source_lifecycle() {
    assert_pending_transport_report_admission(true, true).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn live_transport_report_waits_for_admission() {
    assert_pending_transport_report_admission(false, false).await;
    assert_pending_transport_report_admission(true, false).await;
}

async fn assert_pending_transport_report_admission(hold_lifecycle: bool, close_source: bool) {
    let server = create_test_server().await;
    let (reporter, _receiver) = register_router_test_client(&server).await;
    server.set_client_protocol(
        &reporter,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay, Transport::WebRtc],
            topologies: vec![Topology::Relay, Topology::Mesh],
        },
    );
    let report = |connected| ClientMessage::TransportStatus {
        transport: Transport::WebRtc,
        connected,
    };
    server.handle_client_message(&reporter, report(true)).await;
    let lifecycle = server.client_lifecycle(&reporter).unwrap();
    let pause = super::message_router::arm_socket_dispatch_pause(reporter);
    let caller_server = Arc::clone(&server);
    let source = Arc::clone(&lifecycle);
    let mut caller = tokio::spawn(async move {
        caller_server
            .handle_client_message_from_lifecycle(&reporter, report(false), source)
            .await;
    });
    timeout(Duration::from_secs(1), pause.reached.notified())
        .await
        .expect("report passed the router's activity refresh");

    let held = if hold_lifecycle {
        lifecycle.lock().await
    } else {
        lifecycle.lock_transport_reports().await
    };
    pause.release.notify_one();
    let bound = Duration::from_millis(10);
    assert!(timeout(bound, &mut caller).await.is_err());
    assert_eq!(
        server.client_transport_status(&reporter),
        Some((Transport::WebRtc, true))
    );

    if close_source {
        assert!(server
            .connection_manager
            .request_close_for(&reporter, crate::coordination::CloseReason::Unregistered));
        timeout(bound, &mut caller)
            .await
            .expect("close must finish the report while its admission gate stays held")
            .expect("router caller completes");
        drop(held);
    } else {
        drop(held);
        timeout(bound, &mut caller)
            .await
            .expect("live report completes when admission becomes available")
            .expect("router caller completes");
    }
    assert_eq!(
        server.client_transport_status(&reporter),
        Some((Transport::WebRtc, close_source))
    );
    assert_eq!(
        server.metrics.relay_fallback.load(Ordering::Relaxed),
        u64::from(!close_source)
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn parked_transport_report_stops_when_reporter_is_evicted() {
    assert_evicted_reporter_status_is_canceled(true).await;
}

async fn assert_evicted_reporter_status_is_canceled(observer_backpressured: bool) {
    let server = create_test_server().await;
    let (observer, mut observer_rx) = register_router_test_client(&server).await;
    let (reporter, reporter_rx) = register_router_test_client(&server).await;
    let mut room_code = None;
    for (player, name) in [(observer, "Observer"), (reporter, "Reporter")] {
        server.set_client_protocol(
            &player,
            NegotiatedProtocol {
                version: 3,
                transports: vec![Transport::Relay, Transport::WebRtc],
                topologies: vec![Topology::Relay, Topology::Mesh],
            },
        );
        server
            .handle_client_message(
                &player,
                ClientMessage::JoinRoom {
                    game_name: "transport-reporter-eviction".into(),
                    room_code: room_code.clone(),
                    player_name: name.into(),
                    max_players: Some(2),
                    supports_authority: Some(false),
                    relay_transport: None,
                    password: None,
                    join_only: None,
                },
            )
            .await;
        if player == observer {
            let joined = next_routed_test_message(&mut observer_rx, "observer RoomJoined").await;
            let ServerMessage::RoomJoined(payload) = joined.as_ref() else {
                panic!("expected RoomJoined: {joined:?}");
            };
            room_code = Some(payload.room_code.clone());
        }
    }
    drain_until_routed_player_joined(&mut observer_rx, reporter, "reporter join").await;
    let room_id = server.get_client_room(&reporter).await.unwrap();
    let sender_stamp = server
        .connection_manager
        .current_relay_stamp_in_room(&reporter, &room_id)
        .unwrap();
    let close = server
        .connection_manager
        .close_signal_for(&reporter)
        .unwrap();
    let report = |connected| ClientMessage::TransportStatus {
        transport: Transport::WebRtc,
        connected,
    };
    server.handle_client_message(&reporter, report(true)).await;
    assert!(matches!(
        next_routed_test_message(&mut observer_rx, "live reporter status").await.as_ref(),
        ServerMessage::PeerTransportStatus { peer_id, connected: true, .. } if *peer_id == reporter
    ));

    let pause = super::message_router::arm_transport_status_delivery_pause(reporter);
    let status_server = Arc::clone(&server);
    let mut status_task = tokio::spawn(async move {
        status_server
            .handle_client_message(&reporter, report(false))
            .await;
    });
    timeout(Duration::from_secs(1), pause.reached.notified())
        .await
        .expect("fallback report reaches delivery");

    let coordinator = server.message_coordinator.as_ref();
    for _ in 0..reporter_rx.capacity() {
        assert!(coordinator
            .send_to_player_in_room(&reporter, &room_id, Arc::new(ServerMessage::Pong))
            .await
            .unwrap());
    }
    assert_eq!(reporter_rx.capacity(), 0);
    let mut evict_reporter = Box::pin(coordinator.send_to_player_in_room(
        &reporter,
        &room_id,
        Arc::new(ServerMessage::Pong),
    ));
    assert!(futures_util::poll!(evict_reporter.as_mut()).is_pending());

    if observer_backpressured {
        // The reporter's capacity deadline expires first. Keep the observer's
        // report parked until the server requests the reporter's close.
        tokio::time::advance(Duration::from_millis(100)).await;
        for _ in 0..observer_rx.max_capacity() {
            assert!(coordinator
                .send_to_player_in_room(&observer, &room_id, Arc::new(ServerMessage::Pong))
                .await
                .unwrap());
        }
        pause.release.notify_one();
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
        .expect("the fallback report waits for observer capacity");
    }

    assert!(!evict_reporter.await.unwrap());
    assert_eq!(
        close.requested_reason(),
        Some(crate::coordination::CloseReason::SlowConsumer)
    );
    assert_eq!(
        coordinator
            .routed_player_pair(&room_id, &reporter, &observer)
            .await
            .unwrap(),
        Some([false, true])
    );
    assert_eq!(
        server
            .connection_manager
            .current_relay_stamp_in_room(&reporter, &room_id),
        Some(sender_stamp),
        "queue eviction runs before connection teardown"
    );

    if !observer_backpressured {
        pause.release.notify_one();
    }
    timeout(Duration::from_millis(10), &mut status_task)
        .await
        .expect("reporter eviction must cancel delivery before observer capacity returns")
        .unwrap();
    if observer_backpressured {
        assert_eq!(observer_rx.len(), observer_rx.max_capacity());
        for _ in 0..observer_rx.max_capacity() {
            let filler = observer_rx.try_recv().expect("observer queue filler");
            assert!(matches!(filler.as_ref(), ServerMessage::Pong));
        }
    }
    super::message_router::disarm_transport_status_delivery_pause(&reporter);
    let outcome = observer_rx.try_recv();
    assert!(
        matches!(outcome, Err(mpsc::error::TryRecvError::Empty)),
        "evicted reporter must not publish a fallback: {outcome:?}"
    );
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        1
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn canceled_transport_report_finishes_partial_fanout() {
    let server = create_test_server().await;
    let mut peers = Vec::new();
    let mut room_code = None;
    for name in ["healthy", "slow", "reporter"] {
        let (player, mut receiver) = register_router_test_client(&server).await;
        server.set_client_protocol(
            &player,
            NegotiatedProtocol {
                version: 3,
                transports: vec![Transport::Relay, Transport::WebRtc],
                topologies: vec![Topology::Relay, Topology::Mesh],
            },
        );
        server
            .handle_client_message(
                &player,
                ClientMessage::JoinRoom {
                    game_name: "partial-status".into(),
                    room_code: room_code.clone(),
                    player_name: name.into(),
                    max_players: Some(3),
                    supports_authority: Some(false),
                    relay_transport: None,
                    password: None,
                    join_only: None,
                },
            )
            .await;
        let joined = next_routed_test_message(&mut receiver, "RoomJoined").await;
        let ServerMessage::RoomJoined(payload) = joined.as_ref() else {
            panic!("expected RoomJoined: {joined:?}");
        };
        room_code = Some(payload.room_code.clone());
        peers.push((player, receiver));
    }
    let (reporter, _reporter_rx) = peers.pop().unwrap();
    let (slow, mut slow_rx) = peers.pop().unwrap();
    let (_, mut healthy_rx) = peers.pop().unwrap();
    for receiver in [&mut healthy_rx, &mut slow_rx] {
        drain_until_routed_player_joined(receiver, reporter, "reporter join").await;
    }
    for _ in 0..slow_rx.max_capacity() {
        server
            .message_coordinator
            .send_to_player(&slow, Arc::new(ServerMessage::Pong))
            .await
            .unwrap();
    }
    let report_server = Arc::clone(&server);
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
    assert!(
        matches!(next_routed_test_message(&mut healthy_rx, "healthy status").await.as_ref(),
        ServerMessage::PeerTransportStatus { peer_id, connected: false, .. } if *peer_id == reporter)
    );
    assert_eq!(
        server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed),
        1
    );
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    for _ in 0..slow_rx.max_capacity() {
        assert!(matches!(
            next_routed_test_message(&mut slow_rx, "queue filler")
                .await
                .as_ref(),
            ServerMessage::Pong
        ));
    }
    assert!(
        matches!(next_routed_test_message(&mut slow_rx, "retained slow status").await.as_ref(),
        ServerMessage::PeerTransportStatus { peer_id, connected: false, .. } if *peer_id == reporter)
    );
    server
        .handle_client_message(
            &reporter,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: false,
            },
        )
        .await;
    let healthy_rx_tail = healthy_rx.try_recv();
    assert!(matches!(
        healthy_rx_tail,
        Err(mpsc::error::TryRecvError::Empty)
    ));
    let slow_rx_tail = slow_rx.try_recv();
    assert!(matches!(
        slow_rx_tail,
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        1
    );
}

// Issue #826: concurrent public-library calls must preserve transport transitions.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn concurrent_transport_reports_publish_in_acceptance_order() {
    for (first_connected, cancel_first, duplicate) in [
        (true, false, false),
        (false, false, false),
        (true, true, false),
        (false, true, false),
        (true, true, true),
        (false, true, true),
    ] {
        let server = create_test_server().await;
        let mut peers = Vec::new();
        let mut room_code = None;
        for name in ["observer", "reporter"] {
            let (sender, mut receiver) = mpsc::channel(16);
            let player = server
                .connection_manager
                .register_client(
                    sender,
                    crate::coordination::ConnectionCloseSignal::detached(),
                    "127.0.0.1:50160".parse().unwrap(),
                    server.instance_id,
                )
                .await
                .unwrap();
            server.set_client_protocol(
                &player,
                NegotiatedProtocol {
                    version: 3,
                    transports: vec![Transport::Relay, Transport::WebRtc],
                    topologies: vec![Topology::Relay, Topology::Mesh],
                },
            );
            server
                .handle_client_message(
                    &player,
                    ClientMessage::JoinRoom {
                        game_name: "concurrent-status".to_string(),
                        room_code: room_code.clone(),
                        player_name: name.to_string(),
                        max_players: Some(2),
                        supports_authority: Some(false),
                        relay_transport: None,
                        password: None,
                        join_only: None,
                    },
                )
                .await;
            let joined = next_routed_test_message(&mut receiver, "RoomJoined").await;
            let ServerMessage::RoomJoined(payload) = joined.as_ref() else {
                panic!("expected RoomJoined: {joined:?}");
            };
            room_code = Some(payload.room_code.clone());
            peers.push((player, receiver));
        }
        let (reporter, _reporter_rx) = peers.pop().unwrap();
        let (_, mut observer_rx) = peers.pop().unwrap();
        drain_until_routed_player_joined(&mut observer_rx, reporter, "reporter join").await;

        let pause = super::message_router::arm_transport_status_delivery_pause(reporter);
        let first_server = Arc::clone(&server);
        let first = tokio::spawn(async move {
            first_server
                .handle_client_message(
                    &reporter,
                    ClientMessage::TransportStatus {
                        transport: Transport::WebRtc,
                        connected: first_connected,
                    },
                )
                .await;
        });
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .unwrap();
        /* The serial socket reader cannot exercise concurrent library dispatch. */
        super::message_router::disarm_transport_status_delivery_pause(&reporter);
        let second_connected = if duplicate {
            first_connected
        } else {
            !first_connected
        };
        let second = server.handle_client_message(
            &reporter,
            ClientMessage::TransportStatus {
                transport: Transport::WebRtc,
                connected: second_connected,
            },
        );
        tokio::pin!(second);
        let second_finished = futures_util::poll!(second.as_mut()).is_ready();
        if cancel_first {
            first.abort();
            assert!(first.await.unwrap_err().is_cancelled());
            pause.release.notify_one();
        } else {
            pause.release.notify_one();
            first.await.unwrap();
        }
        if !second_finished {
            second.await;
        }
        let expected_reports = if duplicate {
            vec![first_connected]
        } else {
            vec![first_connected, second_connected]
        };
        for expected in expected_reports {
            let message =
                next_routed_test_message(&mut observer_rx, "ordered transport report").await;
            assert!(
                matches!(message.as_ref(), ServerMessage::PeerTransportStatus {
                peer_id, transport: Transport::WebRtc, connected,
            } if *peer_id == reporter && *connected == expected),
                "first={first_connected}, canceled={cancel_first}, expected={expected}, observed={message:?}"
            );
        }
        assert_eq!(
            server.client_transport_status(&reporter),
            Some((Transport::WebRtc, second_connected))
        );
        server
            .handle_client_message(
                &reporter,
                ClientMessage::TransportStatus {
                    transport: Transport::WebRtc,
                    connected: second_connected,
                },
            )
            .await;
        let observer_outcome = observer_rx.try_recv();
        assert!(
            matches!(observer_outcome, Err(mpsc::error::TryRecvError::Empty)),
            "a duplicate report must stay silent"
        );
        assert_eq!(
            server
                .metrics
                .transport_status_fanout
                .load(Ordering::Relaxed),
            if duplicate { 1 } else { 2 }
        );
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn join_room_request_is_forwarded_to_room_service() {
    let server = create_test_server().await;
    let (sender, mut receiver) = mpsc::channel(4);
    let addr: SocketAddr = "127.0.0.1:50001".parse().unwrap();
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            addr,
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");

    server
        .handle_client_message_from_lifecycle(
            &player_id,
            ClientMessage::JoinRoom {
                game_name: "game".to_string(),
                room_code: None,
                player_name: "Player".to_string(),
                max_players: Some(2),
                supports_authority: Some(true),
                relay_transport: None,

                password: None,
                join_only: None,
            },
            server
                .connection_manager
                .client_lifecycle(&player_id)
                .expect("join source lifecycle"),
        )
        .await;

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("channel still open")
        .expect("room join response present");

    match response.as_ref() {
        ServerMessage::RoomJoined(ref p) => {
            assert_eq!(p.player_id, player_id);
        }
        other => panic!("unexpected join response: {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_room_operations_echo_ids_and_reject_stale_responses() {
    let server = create_test_server().await;
    let (sender, mut receiver) = mpsc::channel(16);
    let injection_sender = sender.clone();
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:50070".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");
    server.set_client_room_operation_ids(&player_id, true);

    let old_id = uuid::Uuid::from_u128(1);
    server
        .handle_client_message(
            &player_id,
            ClientMessage::RoomOperation {
                operation_id: old_id,
                operation: Box::new(RoomOperationRequest::JoinRoom {
                    game_name: "game".to_string(),
                    room_code: None,
                    player_name: String::new(),
                    max_players: Some(2),
                    supports_authority: Some(true),
                    relay_transport: None,

                    password: None,
                    join_only: None,
                }),
            },
        )
        .await;
    let stale = next_routed_test_message(&mut receiver, "old correlated join failure").await;
    assert!(matches!(
        stale.as_ref(),
        ServerMessage::RoomOperationResult { operation_id, result }
            if *operation_id == old_id
                && matches!(result.as_ref(), RoomOperationResult::RoomJoinFailed { .. })
    ));

    let pending_id = uuid::Uuid::from_u128(2);
    let observe_pending_response = |pending: &mut Option<uuid::Uuid>, message: &ServerMessage| {
        let matches_pending = matches!(
            message,
            ServerMessage::RoomOperationResult { operation_id, .. }
                if Some(*operation_id) == *pending
        );
        if matches_pending {
            *pending = None;
        }
        matches_pending
    };
    let database = server
        .database()
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory database");
    database.pause_next_get_room_by_id_for_test();
    let pending_join = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server
                .handle_client_message(
                    &player_id,
                    ClientMessage::RoomOperation {
                        operation_id: pending_id,
                        operation: Box::new(RoomOperationRequest::JoinRoom {
                            game_name: "game".to_string(),
                            room_code: None,
                            player_name: "Alice".to_string(),
                            max_players: Some(2),
                            supports_authority: Some(true),
                            relay_transport: None,

                            password: None,
                            join_only: None,
                        }),
                    },
                )
                .await;
        })
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        database.wait_for_paused_get_room_by_id_for_test(),
    )
    .await
    .expect("newer join reaches the deterministic pending gate");
    let mut pending_operation = Some(pending_id);
    let membership_before_injection = server.get_client_room(&player_id).await;
    injection_sender
        .send(Arc::clone(&stale))
        .await
        .expect("inject duplicate old response through the client channel");
    let injected =
        next_routed_test_message(&mut receiver, "old response while newer join is pending").await;
    assert!(
        !observe_pending_response(&mut pending_operation, injected.as_ref()),
        "an injected old same-kind response must not clear the newer operation fence"
    );
    assert_eq!(pending_operation, Some(pending_id));
    assert_eq!(
        server.get_client_room(&player_id).await,
        membership_before_injection,
        "the injected stale response must not mutate the pending join's provisional membership"
    );
    assert!(
        !pending_join.is_finished(),
        "the newer join remains pending"
    );

    database.release_paused_get_room_by_id_for_test();
    pending_join
        .await
        .expect("newer join task must not panic after gate release");
    let current = next_routed_test_message(&mut receiver, "new correlated join result").await;
    assert!(matches!(
        current.as_ref(),
        ServerMessage::RoomOperationResult { operation_id, result }
            if *operation_id == pending_id
                && matches!(result.as_ref(), RoomOperationResult::RoomJoined(_))
    ));
    assert!(observe_pending_response(
        &mut pending_operation,
        current.as_ref()
    ));
    assert_eq!(pending_operation, None);

    let leave_id = uuid::Uuid::from_u128(3);
    server
        .handle_client_message(
            &player_id,
            ClientMessage::RoomOperation {
                operation_id: leave_id,
                operation: Box::new(RoomOperationRequest::LeaveRoom),
            },
        )
        .await;
    assert!(matches!(
        next_room_operation_result(&mut receiver, leave_id, "correlated RoomLeft")
            .await
            .as_ref(),
        ServerMessage::RoomOperationResult { operation_id, result }
            if *operation_id == leave_id
                && matches!(result.as_ref(), RoomOperationResult::RoomLeft)
    ));

    let second_leave_id = uuid::Uuid::from_u128(4);
    server
        .handle_client_message(
            &player_id,
            ClientMessage::RoomOperation {
                operation_id: second_leave_id,
                operation: Box::new(RoomOperationRequest::LeaveRoom),
            },
        )
        .await;
    assert!(matches!(
        next_room_operation_result(&mut receiver, second_leave_id, "correlated leave failure")
            .await
            .as_ref(),
        ServerMessage::RoomOperationResult { operation_id, result }
            if *operation_id == second_leave_id
                && matches!(result.as_ref(), RoomOperationResult::OperationFailed { .. })
    ));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn room_operation_requires_explicit_capability_negotiation() {
    let server = create_test_server().await;
    let (sender, mut receiver) = mpsc::channel(4);
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:50071".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");
    server
        .handle_client_message(
            &player_id,
            ClientMessage::RoomOperation {
                operation_id: uuid::Uuid::from_u128(9),
                operation: Box::new(RoomOperationRequest::LeaveRoom),
            },
        )
        .await;
    assert!(matches!(
        next_routed_test_message(&mut receiver, "unnegotiated operation error")
            .await
            .as_ref(),
        ServerMessage::Error {
            error_code: Some(crate::protocol::ErrorCode::UnsupportedProtocolVersion),
            ..
        }
    ));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_spectator_operations_echo_success_and_failure_ids() {
    let server = create_test_server().await;
    let (creator_tx, mut creator_rx) = mpsc::channel(16);
    let creator = server
        .connection_manager
        .register_client(
            creator_tx,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:50072".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("creator registration succeeds");
    server
        .handle_client_message(
            &creator,
            ClientMessage::JoinRoom {
                game_name: "spectator-operations".to_string(),
                room_code: None,
                player_name: "Creator".to_string(),
                max_players: Some(2),
                supports_authority: Some(true),
                relay_transport: None,

                password: None,
                join_only: None,
            },
        )
        .await;
    let room_code = match next_routed_test_message(&mut creator_rx, "creator RoomJoined")
        .await
        .as_ref()
    {
        ServerMessage::RoomJoined(payload) => payload.room_code.clone(),
        message => panic!("expected RoomJoined, got {message:?}"),
    };

    let (spectator_tx, mut spectator_rx) = mpsc::channel(16);
    let spectator = server
        .connection_manager
        .register_client(
            spectator_tx,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:50073".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("spectator registration succeeds");
    server.set_client_room_operation_ids(&spectator, true);

    let missing_id = uuid::Uuid::from_u128(10);
    server
        .handle_client_message(
            &spectator,
            ClientMessage::RoomOperation {
                operation_id: missing_id,
                operation: Box::new(RoomOperationRequest::JoinAsSpectator {
                    game_name: "spectator-operations".to_string(),
                    room_code: "ZZZZZZ".to_string(),
                    spectator_name: "Watcher".to_string(),

                    password: None,
                }),
            },
        )
        .await;
    assert!(matches!(
        next_routed_test_message(&mut spectator_rx, "correlated spectator join failure").await.as_ref(),
        ServerMessage::RoomOperationResult { operation_id, result }
            if *operation_id == missing_id
                && matches!(result.as_ref(), RoomOperationResult::SpectatorJoinFailed { .. })
    ));

    let join_id = uuid::Uuid::from_u128(11);
    server
        .handle_client_message_from_lifecycle(
            &spectator,
            ClientMessage::RoomOperation {
                operation_id: join_id,
                operation: Box::new(RoomOperationRequest::JoinAsSpectator {
                    game_name: "spectator-operations".to_string(),
                    room_code,
                    spectator_name: "Watcher".to_string(),

                    password: None,
                }),
            },
            server
                .connection_manager
                .client_lifecycle(&spectator)
                .expect("spectator join source lifecycle"),
        )
        .await;
    assert!(matches!(
        next_routed_test_message(&mut spectator_rx, "correlated SpectatorJoined").await.as_ref(),
        ServerMessage::RoomOperationResult { operation_id, result }
            if *operation_id == join_id
                && matches!(result.as_ref(), RoomOperationResult::SpectatorJoined(_))
    ));

    let (other, _other_rx) = register_router_test_client(&server).await;
    let wrong_lifecycle = server
        .connection_manager
        .client_lifecycle(&other)
        .expect("other socket lifecycle");
    assert!(server
        .spectator_service
        .leave_operation_from_lifecycle(&spectator, None, Some(wrong_lifecycle))
        .await
        .is_err());
    assert!(server.spectator_service.is_spectating(&spectator));

    let leave_id = uuid::Uuid::from_u128(12);
    server
        .handle_client_message_from_lifecycle(
            &spectator,
            ClientMessage::RoomOperation {
                operation_id: leave_id,
                operation: Box::new(RoomOperationRequest::LeaveSpectator),
            },
            server
                .connection_manager
                .client_lifecycle(&spectator)
                .expect("spectator socket lifecycle"),
        )
        .await;
    assert!(matches!(
        next_routed_test_message(&mut spectator_rx, "correlated SpectatorLeft").await.as_ref(),
        ServerMessage::RoomOperationResult { operation_id, result }
            if *operation_id == leave_id
                && matches!(result.as_ref(), RoomOperationResult::SpectatorLeft { .. })
    ));

    let second_leave_id = uuid::Uuid::from_u128(13);
    server
        .handle_client_message(
            &spectator,
            ClientMessage::RoomOperation {
                operation_id: second_leave_id,
                operation: Box::new(RoomOperationRequest::LeaveSpectator),
            },
        )
        .await;
    assert!(matches!(
        next_routed_test_message(&mut spectator_rx, "correlated spectator leave failure").await.as_ref(),
        ServerMessage::RoomOperationResult { operation_id, result }
            if *operation_id == second_leave_id
                && matches!(result.as_ref(), RoomOperationResult::OperationFailed { .. })
    ));
}

async fn register_router_test_client(
    server: &EnhancedGameServer,
) -> (PlayerId, mpsc::Receiver<Arc<ServerMessage>>) {
    let (sender, receiver) = mpsc::channel(16);
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:50074".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");
    (player_id, receiver)
}

/// Build a claimable reconnect opportunity: `victim` is a seated v3 member of a
/// room with `existing`, then disconnects through the standard record-and-unroute
/// sequence, leaving a live reconnect token behind.
async fn setup_claimable_reconnect(
    server: &EnhancedGameServer,
) -> (
    PlayerId,
    uuid::Uuid,
    String,
    PlayerId,
    mpsc::Receiver<Arc<ServerMessage>>,
) {
    let (existing, _existing_rx) = register_router_test_client(server).await;
    let (victim, _old_victim_rx) = register_router_test_client(server).await;
    let (impostor, impostor_rx) = register_router_test_client(server).await;
    for player_id in [existing, victim] {
        server.set_client_protocol(
            &player_id,
            NegotiatedProtocol {
                version: 3,
                transports: vec![Transport::Relay, Transport::WebRtc],
                topologies: vec![Topology::Relay, Topology::Mesh],
            },
        );
    }

    let room_id = server
        .database
        .create_room(
            "router-reconnect".to_string(),
            None,
            4,
            true,
            existing,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds")
        .id;
    server
        .database
        .add_player_to_room(
            &room_id,
            crate::protocol::PlayerInfo {
                id: victim,
                name: "victim".to_string(),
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
            },
        )
        .await
        .expect("add victim member");
    server
        .connection_manager
        .assign_client_to_room(&existing, room_id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&victim, room_id)
        .await;

    let victim_info = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup")
        .expect("room exists")
        .players
        .get(&victim)
        .cloned()
        .expect("victim member exists");
    let token = server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(
            victim,
            room_id,
            false,
            Some(victim_info),
            server
                .connection_manager
                .game_data_epoch(&victim)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room_id, &victim)
        .await
        .expect("remove disconnected victim");
    server.connection_manager.remove_client(&victim);
    server
        .message_coordinator
        .unregister_local_client(&victim)
        .await
        .expect("unroute disconnected victim");

    (impostor, room_id, token, victim, impostor_rx)
}

/// The message router is public dispatch surface, but it cannot perform a
/// reconnect identity swap: only the connection task owns the socket's
/// `effective_player_id`. Even with a fully valid, claimable token, a
/// `Reconnect` that reaches the router must be refused with a coded error and
/// must not move any identity — otherwise the routing map would move to the
/// reconnected identity while this socket keeps stamping frames as the
/// transient sender (a silent self-zombie).
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn router_refuses_reconnect_frames_even_with_a_claimable_token() {
    let server = create_test_server().await;
    let (impostor, room_id, token, victim, mut impostor_rx) =
        setup_claimable_reconnect(&server).await;

    server
        .handle_client_message(
            &impostor,
            ClientMessage::Reconnect {
                player_id: victim,
                room_id,
                auth_token: token,
            },
        )
        .await;

    assert!(matches!(
        next_routed_test_message(&mut impostor_rx, "router reconnect refusal")
            .await
            .as_ref(),
        ServerMessage::Error {
            error_code: Some(crate::protocol::ErrorCode::ReconnectionFailed),
            ..
        }
    ));
    assert!(
        !server.connection_manager.has_client(&victim),
        "router dispatch must never swap the routing identity to the reconnect target"
    );
    assert!(
        server.connection_manager.has_client(&impostor),
        "the dispatching connection must remain registered under its own id"
    );
}

/// Same fail-closed contract for the correlated `RoomOperation` reconnect form:
/// the refusal must echo the operation id so the client can correlate it.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn router_refuses_correlated_reconnect_operations_with_an_echoed_id() {
    let server = create_test_server().await;
    let (impostor, room_id, token, victim, mut impostor_rx) =
        setup_claimable_reconnect(&server).await;
    server.set_client_room_operation_ids(&impostor, true);

    let operation_id = uuid::Uuid::from_u128(77);
    server
        .handle_client_message(
            &impostor,
            ClientMessage::RoomOperation {
                operation_id,
                operation: Box::new(RoomOperationRequest::Reconnect {
                    player_id: victim,
                    room_id,
                    auth_token: token,
                }),
            },
        )
        .await;

    assert!(matches!(
        next_routed_test_message(&mut impostor_rx, "correlated router reconnect refusal")
            .await
            .as_ref(),
        ServerMessage::RoomOperationResult { operation_id: echoed, result }
            if *echoed == operation_id
                && matches!(
                    result.as_ref(),
                    RoomOperationResult::OperationFailed {
                        error_code: Some(crate::protocol::ErrorCode::ReconnectionFailed),
                        ..
                    }
                )
    ));
    assert!(
        !server.connection_manager.has_client(&victim),
        "router dispatch must never swap the routing identity to the reconnect target"
    );
}

/// #1448: unknown routing uses stored IDs and the same report delivery contract.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transport_status_unknown_routing_preserves_filtered_delivery_and_errors() {
    use crate::database::GameDatabase;
    use crate::distributed::InMemoryDistributedLock;
    use crate::protocol::PlayerInfo;

    let database = Arc::new(InMemoryDatabase::new());
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        super::room_service_tests::coordinator_without_routing_snapshot(),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let reporter = PlayerId::from_u128(1);
    let room = database
        .create_room(
            "status-fallback".into(),
            None,
            4,
            false,
            reporter,
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    let mut receivers = Vec::new();
    for index in 1..=4 {
        let id = PlayerId::from_u128(index);
        let (sender, receiver) = mpsc::channel(8);
        server.connect_client(id, sender).await;
        if index != 3 {
            server.set_client_protocol(
                &id,
                NegotiatedProtocol {
                    version: 3,
                    transports: vec![Transport::Relay, Transport::WebRtc],
                    topologies: vec![Topology::Mesh],
                },
            );
        }
        if index <= 3 {
            if index > 1 {
                assert!(database
                    .add_player_to_room(
                        &room.id,
                        PlayerInfo {
                            id,
                            name: format!("player-{index}"),
                            is_authority: false,
                            is_ready: false,
                            connected_at: None,
                            connection_info: None,
                            epoch: None,
                            seq: None,
                            sender_index: None,
                            region_id: "test".into(),
                            game_data_codecs: None,
                            game_data_format: None,
                        }
                    )
                    .await
                    .unwrap());
            }
            server
                .connection_manager
                .assign_client_to_room(&id, room.id)
                .await;
        }
        receivers.push(receiver);
    }
    assert!(server
        .message_coordinator
        .routed_player_ids(&room.id)
        .await
        .unwrap()
        .is_none());
    let report = |connected| ClientMessage::TransportStatus {
        transport: Transport::WebRtc,
        connected,
    };
    server.handle_client_message(&reporter, report(true)).await;
    let received = receivers[1].try_recv().unwrap();
    assert!(
        matches!(received.as_ref(), ServerMessage::PeerTransportStatus {
        peer_id, transport: Transport::WebRtc, connected: true,
    } if *peer_id == reporter)
    );
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        1
    );
    for receiver in &mut receivers {
        let trailing = receiver.try_recv();
        assert!(matches!(trailing, Err(mpsc::error::TryRecvError::Empty)));
    }

    // A failed snapshot updates local truth without sending or charging a fan-out.
    database.fail_get_room_players_for_test(true);
    server.handle_client_message(&reporter, report(false)).await;
    assert_eq!(
        server.client_transport_status(&reporter),
        Some((Transport::WebRtc, false))
    );
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        server
            .rate_limiter
            .get_player_stats(&reporter)
            .await
            .unwrap()
            .signals,
        1
    );
    database.fail_get_room_players_for_test(false);
    server.handle_client_message(&reporter, report(true)).await;
    let recovered = receivers[1].try_recv().unwrap();
    assert!(matches!(
        recovered.as_ref(),
        ServerMessage::PeerTransportStatus {
            connected: true,
            ..
        }
    ));
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        2
    );

    // With only a v2 peer left, there is no eligible recipient.
    database
        .remove_player_from_room(&room.id, &PlayerId::from_u128(2))
        .await
        .unwrap();
    server.handle_client_message(&reporter, report(false)).await;
    assert_eq!(
        server
            .metrics
            .transport_status_fanout
            .load(Ordering::Relaxed),
        2
    );
    assert_eq!(
        server
            .rate_limiter
            .get_player_stats(&reporter)
            .await
            .unwrap()
            .signals,
        2
    );
    for receiver in &mut receivers {
        let trailing = receiver.try_recv();
        assert!(matches!(trailing, Err(mpsc::error::TryRecvError::Empty)));
    }
}

/// #1637/#826: routed refusals retain the source command order after observer cancellation.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn canceled_router_refusals_finish_before_later_source_commands() {
    use crate::protocol::ErrorCode;
    for case in 0..4 {
        let server = create_test_server().await;
        let (player, mut receiver) = register_router_test_client(&server).await;
        if case > 0 {
            server.set_client_protocol(
                &player,
                NegotiatedProtocol {
                    version: 3,
                    transports: vec![Transport::Relay, Transport::WebRtc],
                    topologies: vec![Topology::Relay, Topology::Mesh],
                },
            );
        }
        server.set_client_room_operation_ids(&player, case == 3);
        let mut healthy_peers = Vec::new();
        let mut generation = None;
        if case > 0 {
            let mut room_code = None;
            for index in 0..3 {
                let (member, mut member_receiver) = if index == 0 {
                    (player, None)
                } else {
                    let (member, receiver) = register_router_test_client(&server).await;
                    server.set_client_protocol(&member, server.client_protocol(&player));
                    (member, Some(receiver))
                };
                server
                    .handle_join_room(
                        &member,
                        "retained-router-refusal".into(),
                        room_code.clone(),
                        format!("peer-{index}"),
                        Some(3),
                        Some(false),
                        None,
                        None,
                        None,
                    )
                    .await;
                let joined = next_routed_test_message(
                    member_receiver.as_mut().unwrap_or(&mut receiver),
                    "room admission",
                )
                .await;
                let ServerMessage::RoomJoined(payload) = joined.as_ref() else {
                    panic!("{joined:?}");
                };
                room_code = Some(payload.room_code.clone());
                if let Some(receiver) = member_receiver {
                    healthy_peers.push((member, receiver));
                }
            }
            for member in [player, healthy_peers[0].0, healthy_peers[1].0] {
                server.handle_player_ready(&member).await;
            }
            server.handle_start_game(&player).await;
            for messages in std::iter::once(&mut receiver)
                .chain(healthy_peers.iter_mut().map(|(_, messages)| messages))
            {
                let mut plan = None;
                loop {
                    let queued = messages.try_recv();
                    match queued {
                        Ok(message) => match message.as_ref() {
                            ServerMessage::SessionPlan(value) => {
                                assert_eq!(value.topology, Topology::Mesh);
                                assert_eq!(value.transport, Transport::WebRtc);
                                plan = Some(value.generation);
                            }
                            ServerMessage::PlayerJoined { .. }
                            | ServerMessage::LobbyStateChanged { .. }
                            | ServerMessage::GameStarting { .. }
                            | ServerMessage::NewPeer { .. } => {}
                            other => panic!("unexpected mesh setup message: {other:?}"),
                        },
                        Err(mpsc::error::TryRecvError::Empty) => break,
                        Err(error) => panic!("mesh setup connection closed: {error}"),
                    }
                }
                assert!(plan.is_some(), "finalized mesh plan must be delivered");
                if let Some(generation) = generation {
                    assert_eq!(plan, Some(generation));
                }
                generation = plan;
            }
        }
        let operation_id = uuid::Uuid::from_u128(123);
        let reconnect = || RoomOperationRequest::Reconnect {
            player_id: PlayerId::new_v4(),
            room_id: RoomId::new_v4(),
            auth_token: "unused".into(),
        };
        let message = match case {
            0 | 1 => ClientMessage::RoomOperation {
                operation_id,
                operation: Box::new(RoomOperationRequest::LeaveRoom),
            },
            2 => ClientMessage::Reconnect {
                player_id: PlayerId::new_v4(),
                room_id: RoomId::new_v4(),
                auth_token: "unused".into(),
            },
            _ => ClientMessage::RoomOperation {
                operation_id,
                operation: Box::new(reconnect()),
            },
        };
        for _ in 0..receiver.max_capacity() {
            server
                .message_coordinator
                .send_to_player(&player, Arc::new(ServerMessage::Pong))
                .await
                .unwrap();
        }
        let caller_server = Arc::clone(&server);
        let caller = tokio::spawn(async move {
            caller_server.handle_client_message(&player, message).await;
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
        .expect("refusal reaches the full source queue");
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        let lifecycle = server.connection_manager.client_lifecycle(&player).unwrap();
        assert!(
            timeout(Duration::from_millis(20), lifecycle.lock())
                .await
                .is_err(),
            "case {case}: retained refusal must pin source order"
        );
        let ping_server = Arc::clone(&server);
        let ping = tokio::spawn(async move {
            ping_server
                .handle_client_message(&player, ClientMessage::Ping)
                .await;
        });
        if case > 0 {
            let generation = generation.expect("healthy peers have a current mesh plan");
            for direction in 0..2 {
                let source = healthy_peers[direction].0;
                let target = healthy_peers[1 - direction].0;
                let signal = serde_json::json!({"candidate": format!("exact-{case}-{direction}")});
                server
                    .handle_signal_in_generation(&source, target, generation, signal.clone())
                    .await;
                let received = next_routed_test_message(
                    &mut healthy_peers[1 - direction].1,
                    "healthy mesh signaling",
                )
                .await;
                assert!(
                    matches!(received.as_ref(), ServerMessage::Signal { from, generation: observed, signal: payload } if *from == source && *observed == generation && *payload == signal),
                    "{received:?}"
                );
            }
        }
        for _ in 0..receiver.max_capacity() {
            assert!(matches!(
                next_routed_test_message(&mut receiver, "filler")
                    .await
                    .as_ref(),
                ServerMessage::Pong
            ));
        }
        let response = next_routed_test_message(&mut receiver, "retained refusal").await;
        let expected_code = match case {
            0 => ErrorCode::UnsupportedProtocolVersion,
            1 => ErrorCode::InvalidInput,
            _ => ErrorCode::ReconnectionFailed,
        };
        if case == 3 {
            assert!(
                matches!(response.as_ref(), ServerMessage::RoomOperationResult { operation_id: echoed, result } if *echoed == operation_id && matches!(result.as_ref(), RoomOperationResult::OperationFailed { error_code: Some(code), .. } if *code == expected_code)),
                "{response:?}"
            );
        } else {
            assert!(
                matches!(response.as_ref(), ServerMessage::Error { error_code: Some(code), .. } if *code == expected_code),
                "{response:?}"
            );
        }
        assert!(matches!(
            next_routed_test_message(&mut receiver, "later ping")
                .await
                .as_ref(),
            ServerMessage::Pong
        ));
        timeout(Duration::from_secs(1), ping)
            .await
            .unwrap()
            .unwrap();
        let trailing = receiver.try_recv();
        assert!(
            matches!(trailing, Err(mpsc::error::TryRecvError::Empty)),
            "unexpected trailing message: {trailing:?}"
        );
    }
}

/// #1637/#826: an old physical socket cannot send a router refusal to its replacement.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn stale_socket_router_refusals_do_not_reach_replacement_connections() {
    for case in 0..4 {
        let server = create_test_server().await;
        let (player, _old_receiver) = register_router_test_client(&server).await;
        if case > 0 {
            server.set_client_protocol(
                &player,
                NegotiatedProtocol {
                    version: 3,
                    transports: vec![Transport::Relay, Transport::WebRtc],
                    topologies: vec![Topology::Relay, Topology::Mesh],
                },
            );
        }
        server.set_client_room_operation_ids(&player, case == 3);
        let operation_id = uuid::Uuid::from_u128(123);
        let message = match case {
            0 | 1 => ClientMessage::RoomOperation {
                operation_id,
                operation: Box::new(RoomOperationRequest::LeaveRoom),
            },
            2 => ClientMessage::Reconnect {
                player_id: PlayerId::new_v4(),
                room_id: RoomId::new_v4(),
                auth_token: "unused".into(),
            },
            _ => ClientMessage::RoomOperation {
                operation_id,
                operation: Box::new(RoomOperationRequest::Reconnect {
                    player_id: PlayerId::new_v4(),
                    room_id: RoomId::new_v4(),
                    auth_token: "unused".into(),
                }),
            },
        };
        let source = server.client_lifecycle(&player).unwrap();
        let pause = super::message_router::arm_socket_dispatch_pause(player);
        let caller_server = Arc::clone(&server);
        let caller = tokio::spawn(async move {
            caller_server
                .handle_client_message_from_lifecycle(&player, message, source)
                .await;
        });
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .unwrap();
        let (sender, mut receiver) = mpsc::channel(4);
        server
            .connection_manager
            .connect_test_client(player, sender, "127.0.0.1:50100".parse().unwrap())
            .await;
        server.set_client_room_operation_ids(&player, true);
        pause.release.notify_one();
        timeout(Duration::from_secs(1), caller)
            .await
            .unwrap()
            .unwrap();
        let stale = receiver.try_recv();
        assert!(
            matches!(stale, Err(mpsc::error::TryRecvError::Empty)),
            "case {case}: replacement must receive no stale refusal: {stale:?}"
        );
        server
            .handle_client_message(&player, ClientMessage::Ping)
            .await;
        assert!(matches!(
            next_routed_test_message(&mut receiver, "replacement ping")
                .await
                .as_ref(),
            ServerMessage::Pong
        ));
        let trailing = receiver.try_recv();
        assert!(
            matches!(trailing, Err(mpsc::error::TryRecvError::Empty)),
            "unexpected trailing message: {trailing:?}"
        );
    }
}

/// #826: Close interrupts a refusal waiting to acquire source ownership.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_cancels_router_refusal_waiting_for_lifecycle() {
    use crate::coordination::CloseReason;

    let server = create_test_server().await;
    let (player, mut replies) = register_router_test_client(&server).await;
    let lifecycle = server.client_lifecycle(&player).unwrap();
    let pause = super::message_router::arm_socket_dispatch_pause(player);
    let mut dispatch = Box::pin(server.handle_client_message_from_lifecycle(
        &player,
        ClientMessage::Reconnect {
            player_id: PlayerId::new_v4(),
            room_id: RoomId::new_v4(),
            auth_token: "unused".into(),
        },
        Arc::clone(&lifecycle),
    ));
    timeout(Duration::from_secs(1), async {
        tokio::select! {
            _ = &mut dispatch => panic!("dispatch must wait for the test pause"),
            _ = pause.reached.notified() => {}
        }
    })
    .await
    .expect("dispatch reaches the refusal branch");
    let guard = lifecycle.lock().await;
    let attempts = lifecycle.lock_attempt_count_for_test();
    pause.release.notify_one();
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    assert_eq!(lifecycle.lock_attempt_count_for_test(), attempts + 1);

    assert!(server
        .connection_manager
        .request_close_for(&player, CloseReason::ActivityTimeout));
    timeout(Duration::from_millis(10), dispatch)
        .await
        .expect("close must release the refusal before the lifecycle is available");
    let reply = replies.try_recv();
    assert!(
        matches!(reply, Err(mpsc::error::TryRecvError::Empty)),
        "refusal waiting for its lifecycle must leave the reply queue empty: {reply:?}"
    );
    drop(guard);
}

/// #826: Close releases socket ownership even while a refusal has no queue space.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_releases_backpressured_router_refusals() {
    use crate::coordination::CloseReason;

    for correlated in [false, true] {
        let server = create_test_server().await;
        let (player, mut replies) = register_router_test_client(&server).await;
        if correlated {
            server.set_client_protocol(
                &player,
                NegotiatedProtocol {
                    version: 3,
                    transports: vec![Transport::Relay],
                    topologies: vec![Topology::Relay],
                },
            );
        }
        server.set_client_room_operation_ids(&player, correlated);
        let command = if correlated {
            ClientMessage::RoomOperation {
                operation_id: uuid::Uuid::from_u128(123),
                operation: Box::new(RoomOperationRequest::Reconnect {
                    player_id: PlayerId::new_v4(),
                    room_id: RoomId::new_v4(),
                    auth_token: "unused".into(),
                }),
            }
        } else {
            ClientMessage::Reconnect {
                player_id: PlayerId::new_v4(),
                room_id: RoomId::new_v4(),
                auth_token: "unused".into(),
            }
        };

        for _ in 0..replies.max_capacity() {
            server
                .message_coordinator
                .send_to_player(&player, Arc::new(ServerMessage::Pong))
                .await
                .unwrap();
        }
        let lifecycle = server.client_lifecycle(&player).unwrap();
        let dispatch_server = Arc::clone(&server);
        let source = Arc::clone(&lifecycle);
        let dispatch = tokio::spawn(async move {
            dispatch_server
                .handle_client_message_from_lifecycle(&player, command, source)
                .await;
        });
        let backpressure = &server.metrics.websocket_backpressure_events;
        timeout(Duration::from_secs(1), async {
            while backpressure.load(Ordering::Acquire) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("refusal must reach the full reply queue");
        let mut teardown = Box::pin(lifecycle.lock());
        assert!(futures_util::poll!(&mut teardown).is_pending());
        assert!(server
            .connection_manager
            .request_close_for(&player, CloseReason::ActivityTimeout));
        timeout(Duration::from_millis(10), dispatch)
            .await
            .expect("close must release dispatch before reply capacity returns")
            .unwrap();
        drop(
            timeout(Duration::from_millis(10), teardown)
                .await
                .expect("close must release the lifecycle before reply capacity returns"),
        );
        assert_eq!(replies.len(), replies.max_capacity());

        let closed = &server.metrics.websocket_deliveries_channel_closed;
        assert_eq!(closed.load(Ordering::Acquire), 0);
        replies.close();
        timeout(Duration::from_secs(1), async {
            while closed.load(Ordering::Acquire) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("started delivery must account for the closed queue");
        assert_eq!(closed.load(Ordering::Acquire), 1);
        for _ in 0..replies.max_capacity() {
            let filler = replies.recv().await.unwrap();
            assert!(matches!(filler.as_ref(), ServerMessage::Pong));
        }
        assert!(replies.recv().await.is_none());
    }
}

/// #826: A closing socket stops waiting for a frame refusal's lifecycle admission.
#[tokio::test(start_paused = true)]
async fn closing_socket_releases_frame_refusal_lifecycle_wait() {
    use crate::coordination::CloseReason;
    use crate::protocol::ErrorCode;

    let server = create_test_server().await;
    let (player, mut replies) = register_router_test_client(&server).await;
    let lifecycle = server.client_lifecycle(&player).unwrap();
    let guard = lifecycle.lock().await;
    let attempts = lifecycle.lock_attempt_count_for_test();
    let refusal = server.send_error_to_player_from_lifecycle(
        &player,
        "Invalid client message".into(),
        Some(ErrorCode::InvalidInput),
        Arc::clone(&lifecycle),
    );
    tokio::pin!(refusal);
    assert!(futures_util::poll!(&mut refusal).is_pending());
    assert_eq!(lifecycle.lock_attempt_count_for_test(), attempts + 1);

    assert!(server
        .connection_manager
        .request_close_for(&player, CloseReason::ActivityTimeout));
    timeout(Duration::from_millis(10), refusal)
        .await
        .expect("close must release the pending lifecycle wait")
        .unwrap();
    let reply = replies.try_recv();
    assert!(
        matches!(reply, Err(mpsc::error::TryRecvError::Empty)),
        "a refusal canceled before lifecycle admission must leave the queue empty: {reply:?}"
    );
    drop(guard);
}

/// #826: A started frame refusal retains its delivery outcome after socket close.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_releases_backpressured_frame_refusal() {
    use crate::coordination::CloseReason;
    use crate::protocol::ErrorCode;

    let server = create_test_server().await;
    let (player, mut replies) = register_router_test_client(&server).await;
    for _ in 0..replies.max_capacity() {
        server
            .message_coordinator
            .send_to_player(&player, Arc::new(ServerMessage::Pong))
            .await
            .unwrap();
    }
    let lifecycle = server.client_lifecycle(&player).unwrap();
    let source = Arc::clone(&lifecycle);
    let dispatch_server = Arc::clone(&server);
    let dispatch = tokio::spawn(async move {
        dispatch_server
            .send_error_to_player_from_lifecycle(
                &player,
                "Invalid client message".into(),
                Some(ErrorCode::InvalidInput),
                source,
            )
            .await
            .unwrap();
    });
    let backpressure = &server.metrics.websocket_backpressure_events;
    timeout(Duration::from_secs(1), async {
        while backpressure.load(Ordering::Acquire) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("refusal must reach the full reply queue");

    let mut teardown = Box::pin(lifecycle.lock());
    assert!(futures_util::poll!(&mut teardown).is_pending());
    assert!(server
        .connection_manager
        .request_close_for(&player, CloseReason::ActivityTimeout));
    timeout(Duration::from_millis(10), dispatch)
        .await
        .expect("close must release dispatch while the queue is full")
        .unwrap();
    drop(
        timeout(Duration::from_millis(10), teardown)
            .await
            .expect("close must release the lifecycle while the queue is full"),
    );
    let closed = &server.metrics.websocket_deliveries_channel_closed;
    assert_eq!(closed.load(Ordering::Acquire), 0);
    assert_eq!(replies.len(), replies.max_capacity());
    replies.close();
    timeout(Duration::from_secs(1), async {
        while closed.load(Ordering::Acquire) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("started delivery must account for the closed queue");
    assert_eq!(closed.load(Ordering::Acquire), 1);
    for _ in 0..replies.max_capacity() {
        assert!(matches!(
            replies.recv().await.unwrap().as_ref(),
            ServerMessage::Pong
        ));
    }
    assert!(replies.recv().await.is_none());
}

/// #826: A frame refusal waiting for its route must allow real socket teardown.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_socket_frame_refusal_does_not_hold_up_reconnect() {
    use tokio_tungstenite::tungstenite::Message;

    let max_size = ServerConfig::default().max_message_size;
    let oversized = format!(
        "Message too large ({} bytes, max {max_size} bytes)",
        max_size + 1
    );
    for (frame, code, message) in [
        (
            Message::text("{"),
            ErrorCode::InvalidInput,
            "Invalid client message",
        ),
        (
            Message::binary(vec![1]),
            ErrorCode::InvalidInput,
            "Binary payloads are disabled for this connection",
        ),
        (
            Message::text("x".repeat(max_size + 1)),
            ErrorCode::MessageTooLarge,
            oversized.as_str(),
        ),
    ] {
        check_real_socket_refusal(frame, code, message).await;
    }
}

/// #826: A v3 capability refusal waiting for its route must allow real socket teardown.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_socket_router_refusal_does_not_hold_up_reconnect() {
    use tokio_tungstenite::tungstenite::Message;

    let refused = ClientMessage::RoomOperation {
        operation_id: uuid::Uuid::from_u128(123),
        operation: Box::new(RoomOperationRequest::LeaveRoom),
    };
    check_real_socket_refusal(
        Message::text(serde_json::to_string(&refused).unwrap()),
        ErrorCode::InvalidInput,
        "RoomOperation requires the negotiated room_operation_ids capability",
    )
    .await;
}

async fn check_real_socket_refusal(
    refused: tokio_tungstenite::tungstenite::Message,
    expected_code: ErrorCode,
    expected_error: &str,
) {
    use crate::coordination::{CloseReason, MessageCoordinator};
    use crate::protocol::GameDataEncoding;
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

    async fn connect(url: &str) -> Socket {
        let (mut socket, _) = timeout(BOUND, connect_async(url)).await.unwrap().unwrap();
        send(
            &mut socket,
            ClientMessage::Authenticate {
                app_id: "router-refusal-test".into(),
                connect_token: None,
                sdk_version: None,
                platform: None,
                game_data_format: Some(GameDataEncoding::Json),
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

    let coordinator = Arc::new(crate::server::InMemoryMessageCoordinator::new());
    let server = super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        coordinator.clone(),
        Arc::new(crate::server::InMemoryDistributedLock::new()),
        Arc::new(InMemoryDatabase::new()),
    )
    .await;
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
    let mut socket = connect(&url).await;
    send(
        &mut socket,
        ClientMessage::JoinRoom {
            game_name: "websocket-router-refusal".into(),
            room_code: Some("ROUTER".into()),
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
        panic!("source must join");
    };
    let (player, room) = (joined.player_id, joined.room_id);
    let token = joined.reconnection_token.expect("v3 reconnect token");
    assert!(matches!(
        receive(&mut socket).await,
        ServerMessage::LobbyStateChanged { .. }
    ));
    timeout(BOUND, socket.send(refused.clone()))
        .await
        .unwrap()
        .unwrap();
    let reply = receive(&mut socket).await;
    assert!(
        matches!(&reply, ServerMessage::Error { message, error_code: Some(code) }
            if *code == expected_code && message == expected_error),
        "{reply:?}"
    );

    let lifecycle = server.client_lifecycle(&player).unwrap();
    let room_gate = coordinator.lock_room_event_mutation(&room).await;
    let teardown_attempts = room_gate.mutation_attempt_count_for_test();
    let routes = coordinator.local_clients.write().await;
    let deliveries = &coordinator.metrics.websocket_delivery_attempts;
    let prior_deliveries = deliveries.load(Ordering::Acquire);
    timeout(BOUND, socket.send(refused)).await.unwrap().unwrap();
    timeout(BOUND, coordinator.socket_reply_route_wait.notified())
        .await
        .expect("second refusal must wait for routing before close");
    assert!(server
        .connection_manager
        .request_close_for(&player, CloseReason::ActivityTimeout));
    let frame = timeout(BOUND, socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Message::Close(Some(close)) = frame else {
        panic!("expected close before any refusal, got {frame:?}");
    };
    assert_eq!(u16::from(close.code), 4003);
    timeout(
        BOUND,
        room_gate.wait_for_mutation_attempt_after_for_test(teardown_attempts),
    )
    .await
    .expect("teardown must reach the room while the refusal route is held");
    drop(routes);
    // Wait behind any queued route lookup before teardown can publish events.
    drop(
        timeout(BOUND, coordinator.local_clients.write())
            .await
            .expect("the routing map becomes available"),
    );
    assert_eq!(
        deliveries.load(Ordering::Acquire),
        prior_deliveries,
        "a refusal still waiting for routing at close must skip delivery",
    );
    drop(room_gate);
    drop(socket);
    timeout(BOUND, lifecycle.wait_for_unregister())
        .await
        .unwrap();

    let mut replacement = connect(&url).await;
    send(
        &mut replacement,
        ClientMessage::Reconnect {
            player_id: player,
            room_id: room,
            auth_token: token,
        },
    )
    .await;
    let ServerMessage::Reconnected(restored) = receive(&mut replacement).await else {
        panic!("replacement must receive the reconnect baseline");
    };
    assert_eq!((restored.player_id, restored.room_id), (player, room));
    assert!(restored.missed_events.is_empty());
    send(&mut replacement, ClientMessage::Ping).await;
    assert!(matches!(
        receive(&mut replacement).await,
        ServerMessage::Pong
    ));
    drop(replacement);
    shutdown.send(()).unwrap();
    timeout(BOUND, serve).await.unwrap().unwrap();
}
