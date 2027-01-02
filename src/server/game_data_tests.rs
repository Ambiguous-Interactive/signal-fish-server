use super::game_data::one_shot_message_builder;
use crate::protocol::{DeliveryClass, ErrorCode, GameDataEncoding, PlayerId, ServerMessage};
use bytes::Bytes;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Pause a relay at a budget wait (#686), before the close/stamp fence (#826),
/// or after a successful addressed target resolution (#2049).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum RelayAdmissionStage {
    BeforeSenderBudget,
    BeforeRoomBudget,
    StampBoundary,
    AddressedTargetResolved,
}

pub(super) struct RelayAdmissionPause {
    pub(super) reached: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
}

pub(super) fn arm_relay_admission_pause(
    player_id: PlayerId,
    stage: RelayAdmissionStage,
) -> Arc<RelayAdmissionPause> {
    let pause = Arc::new(RelayAdmissionPause {
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    RELAY_ADMISSION_PAUSES.insert((player_id, stage), Arc::clone(&pause));
    pause
}

pub(super) async fn pause_relay_admission(player_id: &PlayerId, stage: RelayAdmissionStage) {
    if let Some((_, pause)) = RELAY_ADMISSION_PAUSES.remove(&(*player_id, stage)) {
        pause.reached.notify_one();
        pause.release.notified().await;
    }
}

static RELAY_ADMISSION_PAUSES: LazyLock<
    dashmap::DashMap<(PlayerId, RelayAdmissionStage), Arc<RelayAdmissionPause>>,
> = LazyLock::new(dashmap::DashMap::new);

struct DropProbe(Arc<AtomicUsize>);

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn one_shot_message_builder_consumes_builder_once_and_defends_against_repeat_calls() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_builder = Arc::clone(&calls);
    let mut builder = one_shot_message_builder(move || {
        calls_for_builder.fetch_add(1, Ordering::Relaxed);
        Some(ServerMessage::Pong)
    });

    assert!(matches!(builder(), Some(ServerMessage::Pong)));
    assert!(
        builder().is_none(),
        "a repeated call must cancel defensively"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn one_shot_message_builder_preserves_cancellation_and_drops_called_capture() {
    let drops = Arc::new(AtomicUsize::new(0));
    let probe = DropProbe(Arc::clone(&drops));
    let mut builder = one_shot_message_builder(move || {
        drop(probe);
        None
    });

    assert!(builder().is_none(), "a missing stamp must cancel the relay");
    assert!(builder().is_none(), "cancellation remains one-shot");
    assert_eq!(drops.load(Ordering::Relaxed), 1);
}

#[test]
fn one_shot_message_builder_drops_uncalled_builder_capture() {
    let drops = Arc::new(AtomicUsize::new(0));
    let probe = DropProbe(Arc::clone(&drops));
    let builder = one_shot_message_builder(move || {
        let _probe = probe;
        Some(ServerMessage::Pong)
    });

    drop(builder);
    assert_eq!(drops.load(Ordering::Relaxed), 1);
}

// ---------------------------------------------------------------------------
// Handler honesty pins (#396 sweep): every rejected game-data write must be
// observable to its sender instead of vanishing.
// ---------------------------------------------------------------------------

mod handler_honesty {
    use super::*;
    use crate::config::{
        CoordinationConfig, MetricsConfig, ProtocolConfig, RelayTypeConfig, SessionConfig,
        TransportSecurityConfig, TurnConfig,
    };
    use crate::coordination::ConnectionCloseSignal;
    use crate::database::{DatabaseConfig, GameDatabase, InMemoryDatabase};
    use crate::distributed::InMemoryDistributedLock;
    use crate::protocol::ConnectionInfo;
    use crate::server::ServerConfig;
    use crate::server::{EnhancedGameServer, InMemoryMessageCoordinator};
    use std::net::SocketAddr;

    static PORT: AtomicU64 = AtomicU64::new(59_400);

    fn next_addr() -> SocketAddr {
        let port = PORT.fetch_add(1, Ordering::Relaxed);
        format!("127.0.0.1:{port}").parse().expect("valid addr")
    }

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

    /// Register one client with the default (pre-v3) negotiated protocol.
    async fn register_client(
        server: &EnhancedGameServer,
    ) -> (PlayerId, mpsc::Receiver<Arc<ServerMessage>>) {
        let (sender, receiver) = mpsc::channel(16);
        let player_id = server
            .connection_manager
            .register_client(
                sender,
                ConnectionCloseSignal::detached(),
                next_addr(),
                server.instance_id,
            )
            .await
            .expect("client registration succeeds");
        (player_id, receiver)
    }

    async fn recv(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) -> Arc<ServerMessage> {
        timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("channel still open")
            .expect("message present")
    }

    /// Receive nothing within a short window: deterministically proves no
    /// message was enqueued because every operation before this is awaited.
    async fn assert_silent(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) {
        match timeout(Duration::from_millis(100), receiver.recv()).await {
            Err(_) => {}
            Ok(Some(message)) => panic!("expected silence, got {message:?}"),
            Ok(None) => panic!("channel closed while checking for silence"),
        }
    }

    fn expect_error(message: Arc<ServerMessage>, expected: ErrorCode) {
        match &*message {
            ServerMessage::Error {
                message,
                error_code,
            } => {
                assert_eq!(
                    *error_code,
                    Some(expected),
                    "error code mismatch: {message}"
                );
            }
            other => panic!("expected an Error frame, got {other:?}"),
        }
    }

    fn drain_setup_messages(
        receiver: &mut mpsc::Receiver<Arc<ServerMessage>>,
    ) -> Vec<Arc<ServerMessage>> {
        let mut messages = Vec::new();
        loop {
            match receiver.try_recv() {
                Ok(message) => {
                    assert!(
                        matches!(
                            message.as_ref(),
                            ServerMessage::RoomJoined { .. }
                                | ServerMessage::PlayerJoined { .. }
                                | ServerMessage::LobbyStateChanged { .. }
                        ),
                        "unexpected setup result: {message:?}"
                    );
                    messages.push(message);
                }
                Err(mpsc::error::TryRecvError::Empty) => return messages,
                Err(mpsc::error::TryRecvError::Disconnected) => panic!("setup connection closed"),
            }
        }
    }

    struct RelayOrderFixture {
        server: Arc<EnhancedGameServer>,
        source: PlayerId,
        target: PlayerId,
        room: crate::protocol::RoomId,
        source_receiver: mpsc::Receiver<Arc<ServerMessage>>,
        target_receiver: crate::coordination::outbound_queue::OutboundReceiver,
    }

    async fn relay_order_fixture() -> RelayOrderFixture {
        use crate::coordination::outbound_queue;
        use crate::coordination::{ClientDeliveryHandle, DeliverySender};
        let server = create_test_server().await;
        let (source, mut source_receiver) = register_client(&server).await;
        let (target, mut target_receiver) = register_client(&server).await;
        for (player, name) in [(source, "source"), (target, "target")] {
            server
                .handle_join_room(
                    &player,
                    "relay-order".into(),
                    Some("ORDER1".into()),
                    name.into(),
                    Some(3),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await;
        }
        drain_setup_messages(&mut source_receiver);
        let messages = drain_setup_messages(&mut target_receiver);
        let baseline = messages
            .into_iter()
            .find(|message| matches!(message.as_ref(), ServerMessage::RoomJoined { .. }))
            .unwrap();
        let room = server.get_client_room(&source).await.unwrap();
        assert_eq!(server.get_client_room(&target).await, Some(room));
        let (target_sender, mut target_receiver) = outbound_queue::channel(1, 8);
        target_sender.set_protocol_version(3);
        let target_sender = DeliverySender::classified(target_sender).next_generation();
        target_sender.try_send(baseline, Some(room)).unwrap();
        let initial = target_receiver.try_recv().unwrap();
        assert!(
            matches!(initial.payload, crate::coordination::outbound_queue::OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::RoomJoined(payload) if payload.room_id == room))
        );
        target_sender
            .try_send(
                Arc::new(ServerMessage::GameData {
                    from_player: source,
                    data: serde_json::json!("prefill"),
                    seq: Some(0),
                    epoch: Some(0),
                    class: None,
                    key: None,
                    sender_index: None,
                }),
                Some(room),
            )
            .unwrap();
        server
            .message_coordinator
            .register_local_client(
                target,
                Some(room),
                ClientDeliveryHandle {
                    sender: target_sender,
                    close: ConnectionCloseSignal::detached(),
                },
            )
            .await
            .unwrap();
        RelayOrderFixture {
            server,
            source,
            target,
            room,
            source_receiver,
            target_receiver,
        }
    }

    fn expect_ordered_payload(
        payload: crate::coordination::outbound_queue::OutboundPayload,
        source: PlayerId,
        epoch: u32,
        seq: u64,
        expected: &str,
    ) {
        use crate::coordination::outbound_queue::OutboundPayload;
        let message = match payload {
            OutboundPayload::Data(delivery) => delivery.message().clone(),
            OutboundPayload::Message(message) => message.as_ref().clone(),
            other => panic!("expected relay data, got {other:?}"),
        };
        match &message {
            ServerMessage::GameData {
                from_player,
                data,
                seq: Some(actual_seq),
                epoch: Some(actual_epoch),
                ..
            } => {
                assert_eq!(*from_player, source);
                assert_eq!(*actual_epoch, epoch);
                assert_eq!(
                    *actual_seq, seq,
                    "reliable relays must preserve stamp order: {message:?}"
                );
                assert_eq!(data, expected);
            }
            ServerMessage::GameDataBinary {
                from_player,
                payload,
                seq: Some(actual_seq),
                epoch: Some(actual_epoch),
                ..
            } => {
                assert_eq!(*from_player, source);
                assert_eq!(*actual_epoch, epoch);
                assert_eq!(
                    *actual_seq, seq,
                    "binary reliable relays must preserve stamp order: {message:?}"
                );
                assert_eq!(payload.as_ref(), expected.as_bytes());
            }
            other => panic!("expected stamped relay data, got {other:?}"),
        }
    }

    // Exercise both socket dispatch paths at the last wait before stamping a relay.
    async fn assert_socket_relay_wait_observes_close(
        binary: bool,
        wait_for_order: bool,
        close_source: bool,
    ) {
        let coordinator = Arc::new(InMemoryMessageCoordinator::new());
        let server =
            crate::server::room_service_tests::create_test_server_with_message_coordinator_and_lock(
                ServerConfig::default(),
                coordinator.clone(),
                Arc::new(InMemoryDistributedLock::new()),
                Arc::new(InMemoryDatabase::new()),
            )
            .await;
        let (source, mut source_rx) = register_client(&server).await;
        let (recipient, mut recipient_rx) = register_client(&server).await;
        for (player, name) in [(source, "source"), (recipient, "recipient")] {
            server
                .handle_join_room(
                    &player,
                    "relay-close".into(),
                    Some("CLOSE1".into()),
                    name.into(),
                    Some(2),
                    None,
                    None,
                    None,
                    None,
                )
                .await;
        }
        drain_setup_messages(&mut source_rx);
        drain_setup_messages(&mut recipient_rx);
        let room = server.get_client_room(&source).await.unwrap();
        assert_eq!(server.get_client_room(&recipient).await, Some(room));
        let close = server.connection_manager.close_signal_for(&source).unwrap();
        let lifecycle = server.connection_manager.client_lifecycle(&source).unwrap();
        let dispatch_lifecycle = Arc::clone(&lifecycle);
        let before = server
            .connection_manager
            .current_relay_stamp_in_room(&source, &room)
            .unwrap();
        let (route_writer, prior_relay) = if wait_for_order {
            (
                None,
                Some(coordinator.relay_order_gates.try_write(source).unwrap()),
            )
        } else {
            (Some(coordinator.room_routing_gates.write(room).await), None)
        };
        let relay = async {
            if binary {
                server
                    .handle_game_data_binary_from_lifecycle(
                        &source,
                        GameDataEncoding::MessagePack,
                        Bytes::from_static(b"exact"),
                        dispatch_lifecycle,
                    )
                    .await;
            } else {
                server
                    .handle_client_message_from_lifecycle(
                        &source,
                        crate::protocol::ClientMessage::GameData {
                            data: serde_json::json!("exact"),
                            class: None,
                            key: None,
                        },
                        dispatch_lifecycle,
                    )
                    .await;
            }
        };
        tokio::pin!(relay);
        assert!(futures_util::poll!(&mut relay).is_pending());
        assert_eq!(server.metrics.game_data_messages.load(Ordering::Relaxed), 1);
        let pending = recipient_rx.try_recv();
        assert!(matches!(pending, Err(mpsc::error::TryRecvError::Empty)));

        if close_source {
            assert!(close.request_close(crate::coordination::CloseReason::SlowConsumer));
            timeout(Duration::from_millis(10), &mut relay)
                .await
                .expect("the closing sender must stop before relay routing or order resumes");
            let teardown = lifecycle.lock_owned();
            tokio::pin!(teardown);
            assert!(futures_util::poll!(&mut teardown).is_ready());
            let after = server
                .connection_manager
                .current_relay_stamp_in_room(&source, &room)
                .unwrap();
            assert_eq!((after.epoch, after.seq), (before.epoch, before.seq));
            let canceled = recipient_rx.try_recv();
            assert!(matches!(canceled, Err(mpsc::error::TryRecvError::Empty)));
        }
        drop(route_writer);
        drop(prior_relay);

        if !close_source {
            timeout(Duration::from_millis(10), relay)
                .await
                .expect("a live sender must finish once the gate opens");
            let delivered = recipient_rx.try_recv().unwrap();
            assert!(
                matches!(
                    (binary, delivered.as_ref()),
                    (
                        true,
                        ServerMessage::GameDataBinary {
                            encoding: GameDataEncoding::MessagePack,
                            ..
                        }
                    ) | (false, ServerMessage::GameData { .. })
                ),
                "the relay must preserve the source frame's lane: {delivered:?}"
            );
            expect_ordered_payload(
                crate::coordination::outbound_queue::OutboundPayload::Message(delivered),
                source,
                before.epoch,
                before.seq + 1,
                "exact",
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn socket_relay_waiting_for_room_routing_stops_on_close() {
        for binary in [false, true] {
            assert_socket_relay_wait_observes_close(binary, false, true).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn socket_relay_waiting_for_send_order_stops_on_close() {
        for binary in [false, true] {
            assert_socket_relay_wait_observes_close(binary, true, true).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn live_socket_relay_delivers_after_route_or_order_gate_opens() {
        for binary in [false, true] {
            for wait_for_order in [false, true] {
                assert_socket_relay_wait_observes_close(binary, wait_for_order, false).await;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn addressed_relay_fences_rejoin_and_orders_behind_backpressure() {
        let coordinator = Arc::new(InMemoryMessageCoordinator::new());
        let server =
            crate::server::room_service_tests::create_test_server_with_message_coordinator_and_lock(
                ServerConfig::default(),
                coordinator.clone(),
                Arc::new(InMemoryDistributedLock::new()),
                Arc::new(InMemoryDatabase::new()),
            )
            .await;
        let (source, mut source_rx) = register_client(&server).await;
        let (target, mut target_rx) = register_client(&server).await;
        let (bystander, mut bystander_rx) = register_client(&server).await;
        let join = |player, name: &'static str| {
            let server = &server;
            async move {
                server
                    .handle_join_room(
                        &player,
                        "addressed-order".into(),
                        Some("ADDR01".into()),
                        name.into(),
                        Some(3),
                        None,
                        None,
                        None,
                        None,
                    )
                    .await;
            }
        };
        for (player, name) in [
            (source, "source"),
            (target, "target"),
            (bystander, "bystander"),
        ] {
            join(player, name).await;
            server.set_client_protocol(
                &player,
                crate::server::NegotiatedProtocol {
                    version: 3,
                    ..crate::server::NegotiatedProtocol::default()
                },
            );
            server.set_client_game_data_format(&player, GameDataEncoding::MessagePack);
            server.set_client_addressed_binary(&player, true);
        }
        for receiver in [&mut source_rx, &mut target_rx, &mut bystander_rx] {
            drain_setup_messages(receiver);
        }
        let lifecycle = server.connection_manager.client_lifecycle(&source).unwrap();
        let send = |payload: u8| {
            server.handle_addressed_game_data_binary_from_lifecycle(
                &source,
                GameDataEncoding::MessagePack,
                Bytes::from(vec![payload]),
                Arc::clone(&lifecycle),
                crate::server::AddressedTarget::Player(target),
            )
        };
        let room = server.get_client_room(&source).await.unwrap();
        let order = coordinator.relay_order_gates.try_write(source).unwrap();
        let stale = send(0);
        tokio::pin!(stale);
        assert!(futures_util::poll!(&mut stale).is_pending());
        server.leave_room(&target).await;
        join(target, "target").await;
        assert_eq!(server.get_client_room(&target).await, Some(room));
        for receiver in [&mut source_rx, &mut target_rx, &mut bystander_rx] {
            loop {
                let received = receiver.try_recv();
                match received {
                    Ok(message) => assert!(
                        matches!(
                            message.as_ref(),
                            ServerMessage::RoomLeft
                                | ServerMessage::RoomJoined(_)
                                | ServerMessage::PlayerLeft { .. }
                                | ServerMessage::PlayerJoined { .. }
                                | ServerMessage::LobbyStateChanged { .. }
                        ),
                        "unexpected rejoin traffic: {message:?}"
                    ),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        panic!("rejoin closed the queue")
                    }
                }
            }
        }
        drop(order);
        stale.await;
        let pending = target_rx.try_recv();
        assert!(matches!(pending, Err(mpsc::error::TryRecvError::Empty)));

        for payload in 1..=16 {
            send(payload).await;
        }
        let parked = send(17);
        tokio::pin!(parked);
        assert!(futures_util::poll!(&mut parked).is_pending());
        let broadcast = server.handle_game_data_binary_from_lifecycle(
            &source,
            GameDataEncoding::MessagePack,
            Bytes::from_static(b"broadcast"),
            Arc::clone(&lifecycle),
        );
        tokio::pin!(broadcast);
        assert!(futures_util::poll!(&mut broadcast).is_pending());
        let pending = bystander_rx.try_recv();
        assert!(matches!(pending, Err(mpsc::error::TryRecvError::Empty)));

        tokio::join!(parked, broadcast, async {
            for n in 1..=17_u8 {
                let message = recv(&mut target_rx).await;
                let ServerMessage::AddressedGameDataBinary {
                    from_player,
                    recipient,
                    payload,
                    receipt,
                    epoch,
                    ..
                } = message.as_ref()
                else {
                    panic!("expected directed data, got {message:?}");
                };
                assert_eq!(
                    (*from_player, *recipient, *receipt, *epoch),
                    (source, target, u64::from(n), 1)
                );
                assert_eq!(payload.as_ref(), &[n]);
            }
            let message = recv(&mut target_rx).await;
            assert!(matches!(
                message.as_ref(),
                ServerMessage::GameDataBinary {
                    seq: Some(1),
                    epoch: Some(1),
                    ..
                }
            ));
        });
        let message = recv(&mut bystander_rx).await;
        assert!(matches!(
            message.as_ref(),
            ServerMessage::GameDataBinary {
                seq: Some(1),
                epoch: Some(1),
                ..
            }
        ));
        let pending = bystander_rx.try_recv();
        assert!(matches!(pending, Err(mpsc::error::TryRecvError::Empty)));
    }

    /// A compact frame addressed to a sender index (#2049) goes to the
    /// incarnation that held the index when it was resolved. If the target
    /// leaves and rejoins before delivery, its new incarnation has a new index
    /// and never receives the frame.
    #[tokio::test(start_paused = true)]
    async fn sender_index_target_never_follows_a_rejoin() {
        use crate::server::game_data_tests::{arm_relay_admission_pause, RelayAdmissionStage};

        let coordinator = Arc::new(InMemoryMessageCoordinator::new());
        let server =
            crate::server::room_service_tests::create_test_server_with_message_coordinator_and_lock(
                ServerConfig::default(),
                coordinator.clone(),
                Arc::new(InMemoryDistributedLock::new()),
                Arc::new(InMemoryDatabase::new()),
            )
            .await;
        let (source, mut source_rx) = register_client(&server).await;
        let (target, mut target_rx) = register_client(&server).await;
        let join = |player, name: &'static str| {
            let server = &server;
            async move {
                server
                    .handle_join_room(
                        &player,
                        "addressed-index".into(),
                        Some("INDEX1".into()),
                        name.into(),
                        Some(2),
                        None,
                        None,
                        None,
                        None,
                    )
                    .await;
            }
        };
        for (player, name) in [(source, "source"), (target, "target")] {
            join(player, name).await;
            server.set_client_protocol(
                &player,
                crate::server::NegotiatedProtocol {
                    version: 3,
                    ..crate::server::NegotiatedProtocol::default()
                },
            );
            server.set_client_game_data_format(&player, GameDataEncoding::MessagePack);
            server.set_client_addressed_binary(&player, true);
        }
        for receiver in [&mut source_rx, &mut target_rx] {
            drain_setup_messages(receiver);
        }
        let room = server.get_client_room(&source).await.unwrap();
        let index_of = |player: &PlayerId| {
            server
                .connection_manager
                .current_relay_stamp_in_room(player, &room)
                .expect("seated")
                .sender_index
        };
        let old_index = index_of(&target);
        assert!(
            matches!(
                server.connection_manager.addressed_sender_index_target(
                    &room,
                    old_index,
                    GameDataEncoding::MessagePack
                ),
                Some((resolved, _)) if resolved == target
            ),
            "before the rejoin, the old index resolves to the target"
        );
        let lifecycle = server.connection_manager.client_lifecycle(&source).unwrap();
        let pause = arm_relay_admission_pause(source, RelayAdmissionStage::AddressedTargetResolved);
        let send = server.handle_addressed_game_data_binary_from_lifecycle(
            &source,
            GameDataEncoding::MessagePack,
            Bytes::from_static(b"stale"),
            lifecycle,
            crate::server::AddressedTarget::SenderIndex(old_index),
        );
        tokio::pin!(send);
        assert!(futures_util::poll!(&mut send).is_pending());
        // The pause fires only after a successful resolution.
        timeout(Duration::from_millis(10), pause.reached.notified())
            .await
            .expect("the target index resolved");
        server.leave_room(&target).await;
        join(target, "target").await;
        assert_ne!(index_of(&target), old_index, "the rejoin takes a new index");
        pause.release.notify_one();
        timeout(Duration::from_millis(10), send).await.unwrap();
        loop {
            match target_rx.try_recv() {
                Ok(message) => assert!(
                    !matches!(
                        message.as_ref(),
                        ServerMessage::AddressedGameDataBinary { .. }
                    ),
                    "a retired index reached the new incarnation: {message:?}"
                ),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(error) => panic!("the target's queue must stay open: {error:?}"),
            }
        }
    }

    /// #826: The router has already refreshed activity when JSON relay
    /// dispatch reaches this second wait on the physical socket's lifecycle.
    #[tokio::test(start_paused = true)]
    async fn queued_json_relay_lifecycle_wait_stops_on_close() {
        check_queued_relay_lifecycle_wait(false, true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn queued_binary_relay_lifecycle_wait_stops_on_close() {
        check_queued_relay_lifecycle_wait(true, true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn queued_relay_lifecycle_wait_delivers_while_socket_stays_open() {
        for binary in [false, true] {
            check_queued_relay_lifecycle_wait(binary, false).await;
        }
    }

    async fn check_queued_relay_lifecycle_wait(binary: bool, close_source: bool) {
        use crate::coordination::outbound_queue::TryReceiveError;

        let RelayOrderFixture {
            server,
            source,
            room,
            mut target_receiver,
            ..
        } = relay_order_fixture().await;
        let lifecycle = server.client_lifecycle(&source).unwrap();
        let close = server.connection_manager.close_signal_for(&source).unwrap();
        let before = server
            .connection_manager
            .current_relay_stamp_in_room(&source, &room)
            .unwrap();
        let prefill = target_receiver.try_recv().unwrap();
        expect_ordered_payload(prefill.payload, source, 0, 0, "prefill");

        let pause =
            (!binary).then(|| crate::server::message_router::arm_socket_dispatch_pause(source));
        let mut relay = Box::pin(async {
            if binary {
                server
                    .handle_game_data_binary_from_lifecycle(
                        &source,
                        GameDataEncoding::MessagePack,
                        Bytes::from_static(b"queued"),
                        Arc::clone(&lifecycle),
                    )
                    .await;
            } else {
                server
                    .handle_client_message_from_lifecycle(
                        &source,
                        crate::protocol::ClientMessage::GameData {
                            data: serde_json::json!("queued"),
                            class: None,
                            key: None,
                        },
                        Arc::clone(&lifecycle),
                    )
                    .await;
            }
        });
        if let Some(pause) = &pause {
            assert!(futures_util::poll!(&mut relay).is_pending());
            timeout(Duration::from_secs(1), pause.reached.notified())
                .await
                .expect("JSON must pass the activity refresh");
        }
        let gate = lifecycle.lock().await;
        if let Some(pause) = pause {
            pause.release.notify_one();
        }
        assert!(futures_util::poll!(&mut relay).is_pending());
        let pending = target_receiver.try_recv();
        assert!(
            matches!(pending, Err(TryReceiveError::Empty)),
            "the held gate must prevent delivery: {pending:?}"
        );

        let bound = Duration::from_millis(10);
        if close_source {
            assert!(close.request_close(crate::coordination::CloseReason::ActivityTimeout));
            timeout(bound, &mut relay)
                .await
                .expect("close must finish relay dispatch with the lifecycle gate held");
            let after = server
                .connection_manager
                .current_relay_stamp_in_room(&source, &room)
                .unwrap();
            assert_eq!((after.epoch, after.seq), (before.epoch, before.seq));
            drop(gate);
        } else {
            assert!(timeout(bound, &mut relay).await.is_err());
            drop(gate);
            timeout(bound, &mut relay)
                .await
                .expect("live relay must finish after the lifecycle gate opens");
            let delivered = target_receiver.try_recv().unwrap();
            expect_ordered_payload(
                delivered.payload,
                source,
                before.epoch,
                before.seq + 1,
                "queued",
            );
        }
        let tail = target_receiver.try_recv();
        assert!(
            matches!(tail, Err(TryReceiveError::Empty)),
            "unexpected relay after dispatch: {tail:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn source_close_before_relay_stamp_prevents_fast_path_delivery() {
        use crate::coordination::outbound_queue::TryReceiveError;
        use crate::server::game_data_tests::{arm_relay_admission_pause, RelayAdmissionStage};

        for binary in [false, true] {
            let RelayOrderFixture {
                server,
                source,
                room,
                mut target_receiver,
                ..
            } = relay_order_fixture().await;
            let lifecycle = server.connection_manager.client_lifecycle(&source).unwrap();
            let close = server.connection_manager.close_signal_for(&source).unwrap();
            // Clear the recipient queue so the next delivery has a synchronous
            // route and capacity. Only the source close prevents admission.
            let prefill = target_receiver.try_recv().unwrap();
            expect_ordered_payload(prefill.payload, source, 0, 0, "prefill");
            let pause = arm_relay_admission_pause(source, RelayAdmissionStage::StampBoundary);
            let relay = async {
                if binary {
                    server
                        .handle_game_data_binary_from_lifecycle(
                            &source,
                            GameDataEncoding::MessagePack,
                            Bytes::from_static(b"stale"),
                            lifecycle,
                        )
                        .await;
                } else {
                    server
                        .handle_client_message_from_lifecycle(
                            &source,
                            crate::protocol::ClientMessage::GameData {
                                data: serde_json::json!("stale"),
                                class: None,
                                key: None,
                            },
                            lifecycle,
                        )
                        .await;
                }
            };
            tokio::pin!(relay);
            assert!(futures_util::poll!(&mut relay).is_pending());
            timeout(Duration::from_millis(10), pause.reached.notified())
                .await
                .expect("relay is ready to stamp");
            assert!(close.request_close(crate::coordination::CloseReason::SlowConsumer));
            pause.release.notify_one();
            timeout(Duration::from_millis(10), relay).await.unwrap();

            let stamp = server
                .connection_manager
                .current_relay_stamp_in_room(&source, &room)
                .unwrap();
            assert_eq!(stamp.seq, 0, "a closing source must consume no sequence");
            let canceled = target_receiver.try_recv();
            assert!(matches!(canceled, Err(TryReceiveError::Empty)));
        }
    }

    async fn assert_closing_relay_releases_early_wait(
        binary: bool,
        budget: Option<crate::server::game_data_tests::RelayAdmissionStage>,
    ) {
        use crate::coordination::outbound_queue::TryReceiveError;
        use crate::server::game_data_tests::arm_relay_admission_pause;

        let RelayOrderFixture {
            server,
            source,
            room,
            mut target_receiver,
            ..
        } = relay_order_fixture().await;
        let lifecycle = server.connection_manager.client_lifecycle(&source).unwrap();
        let close = server.connection_manager.close_signal_for(&source).unwrap();
        let pause = budget.map(|stage| arm_relay_admission_pause(source, stage));
        let storage = if budget.is_none() {
            tokio::time::advance(server.config.heartbeat_throttle).await;
            let database = server
                .database
                .as_any()
                .downcast_ref::<InMemoryDatabase>()
                .unwrap();
            Some(database.hold_room_writes_for_test().await)
        } else {
            None
        };
        let mut relay = Box::pin(async {
            if binary {
                server
                    .handle_game_data_binary_from_lifecycle(
                        &source,
                        GameDataEncoding::MessagePack,
                        Bytes::from_static(b"early"),
                        Arc::clone(&lifecycle),
                    )
                    .await;
            } else {
                server
                    .handle_client_message_from_lifecycle(
                        &source,
                        crate::protocol::ClientMessage::GameData {
                            data: serde_json::json!("early"),
                            class: None,
                            key: None,
                        },
                        Arc::clone(&lifecycle),
                    )
                    .await;
            }
        });
        assert!(futures_util::poll!(relay.as_mut()).is_pending());
        if let Some(pause) = pause {
            timeout(Duration::from_millis(10), pause.reached.notified())
                .await
                .expect("relay reaches the selected budget");
        }
        let mut teardown = Box::pin(lifecycle.lock());
        assert!(futures_util::poll!(teardown.as_mut()).is_pending());
        assert!(close.request_close(crate::coordination::CloseReason::SlowConsumer));
        timeout(Duration::from_millis(10), relay)
            .await
            .expect("close must release relay admission while the wait stays blocked");
        assert!(futures_util::poll!(teardown.as_mut()).is_ready());
        let stamp = server
            .connection_manager
            .current_relay_stamp_in_room(&source, &room)
            .unwrap();
        assert_eq!(stamp.seq, 0);
        assert_eq!(server.metrics.game_data_messages.load(Ordering::Relaxed), 0);
        let prefill = target_receiver.try_recv().unwrap();
        expect_ordered_payload(prefill.payload, source, 0, 0, "prefill");
        let remaining = target_receiver.try_recv();
        assert!(matches!(remaining, Err(TryReceiveError::Empty)));
        drop(storage);
    }

    #[tokio::test(start_paused = true)]
    async fn closing_relay_releases_pending_byte_budgets() {
        use crate::server::game_data_tests::RelayAdmissionStage;
        for binary in [false, true] {
            for budget in [
                RelayAdmissionStage::BeforeSenderBudget,
                RelayAdmissionStage::BeforeRoomBudget,
            ] {
                assert_closing_relay_releases_early_wait(binary, Some(budget)).await;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn closing_binary_relay_releases_pending_activity_storage() {
        assert_closing_relay_releases_early_wait(true, None).await;
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_reliable_relays_preserve_stamp_order_after_capacity_release() {
        for binary in [false, true] {
            let RelayOrderFixture {
                server,
                source,
                mut target_receiver,
                ..
            } = relay_order_fixture().await;
            tokio::task::yield_now().await;
            let mut first = Box::pin(async {
                if binary {
                    server
                        .handle_game_data_binary(
                            &source,
                            GameDataEncoding::MessagePack,
                            bytes::Bytes::from_static(b"first"),
                        )
                        .await;
                } else {
                    server
                        .handle_game_data(&source, serde_json::json!("first"), None, None)
                        .await;
                }
            });
            assert!(futures_util::poll!(first.as_mut()).is_pending());
            assert_eq!(
                server
                    .metrics
                    .websocket_backpressure_events
                    .load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            let prefill = target_receiver.try_recv().unwrap();
            expect_ordered_payload(prefill.payload, source, 0, 0, "prefill");
            let mut second = Box::pin(async {
                if binary {
                    server
                        .handle_game_data_binary(
                            &source,
                            GameDataEncoding::MessagePack,
                            bytes::Bytes::from_static(b"second"),
                        )
                        .await;
                } else {
                    server
                        .handle_game_data(&source, serde_json::json!("second"), None, None)
                        .await;
                }
            });
            let second_done = futures_util::poll!(second.as_mut()).is_ready();
            let first_done = futures_util::poll!(first.as_mut()).is_ready();
            let observed = timeout(Duration::from_secs(1), target_receiver.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            expect_ordered_payload(observed.payload, source, 1, 1, "first");
            if !first_done {
                first.await;
            }
            if !second_done {
                second.await;
            }
            let observed = target_receiver.try_recv().unwrap();
            expect_ordered_payload(observed.payload, source, 1, 2, "second");
        }
    }

    /// docs/protocol.md:2206–2215 assigns order when the server allocates a stamp.
    /// Overlapping unstamped handlers may enter in either order. Recipients must
    /// receive their exact payloads in increasing allocated sequence order.
    #[tokio::test(start_paused = true)]
    async fn unstamped_concurrent_relays_linearize_when_their_stamps_are_allocated() {
        for binary in [false, true] {
            let RelayOrderFixture {
                server,
                source,
                room,
                mut target_receiver,
                ..
            } = relay_order_fixture().await;
            tokio::task::yield_now().await;
            let mut first =
                Box::pin(server.handle_game_data(&source, serde_json::json!("A"), None, None));
            assert!(futures_util::poll!(first.as_mut()).is_pending());
            let mut second = Box::pin(async {
                if binary {
                    server
                        .handle_game_data_binary(
                            &source,
                            GameDataEncoding::MessagePack,
                            Bytes::from_static(b"B"),
                        )
                        .await;
                } else {
                    server
                        .handle_game_data(&source, serde_json::json!("B"), None, None)
                        .await;
                }
            });
            assert!(futures_util::poll!(second.as_mut()).is_pending());
            let mut third = Box::pin(async {
                if binary {
                    server
                        .handle_game_data_binary(
                            &source,
                            GameDataEncoding::MessagePack,
                            Bytes::from_static(b"C"),
                        )
                        .await;
                } else {
                    server
                        .handle_game_data(&source, serde_json::json!("C"), None, None)
                        .await;
                }
            });
            assert!(futures_util::poll!(third.as_mut()).is_pending());
            assert_eq!(server.metrics.game_data_messages.load(Ordering::Relaxed), 3);
            let stamp = server
                .connection_manager
                .current_relay_stamp_in_room(&source, &room)
                .unwrap();
            assert_eq!(
                (stamp.epoch, stamp.seq),
                (1, 1),
                "B and C must remain unstamped while A owns the delivery tail"
            );
            assert_eq!(
                server
                    .metrics
                    .websocket_backpressure_events
                    .load(Ordering::Relaxed),
                1
            );
            let prefill = target_receiver.try_recv().unwrap();
            expect_ordered_payload(prefill.payload, source, 0, 0, "prefill");
            let first_delivery = timeout(Duration::from_secs(1), target_receiver.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            expect_ordered_payload(first_delivery.payload, source, 1, 1, "A");
            timeout(Duration::from_secs(1), first).await.unwrap();
            timeout(Duration::from_secs(1), third)
                .await
                .expect("C may allocate before overlapping unstamped B");
            assert!(futures_util::poll!(second.as_mut()).is_pending());
            let stamp = server
                .connection_manager
                .current_relay_stamp_in_room(&source, &room)
                .unwrap();
            assert_eq!((stamp.epoch, stamp.seq), (1, 3));
            let third_delivery = target_receiver.try_recv().unwrap();
            expect_ordered_payload(third_delivery.payload, source, 1, 2, "C");
            timeout(Duration::from_secs(1), second).await.unwrap();
            let second_delivery = target_receiver.try_recv().unwrap();
            expect_ordered_payload(second_delivery.payload, source, 1, 3, "B");
            let remaining = target_receiver.try_recv();
            assert!(matches!(
                remaining,
                Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
            ));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn relay_order_wait_releases_lifecycle_and_cannot_cross_a_same_room_rejoin() {
        use crate::coordination::outbound_queue::{OutboundPayload, TryReceiveError};

        for binary in [false, true] {
            let RelayOrderFixture {
                server,
                source,
                target,
                room,
                mut source_receiver,
                mut target_receiver,
            } = relay_order_fixture().await;
            let (healthy, mut healthy_receiver) = register_client(&server).await;
            server
                .handle_join_room(
                    &healthy,
                    "relay-order".into(),
                    Some("ORDER1".into()),
                    "healthy".into(),
                    Some(3),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await;
            assert_eq!(server.get_client_room(&healthy).await, Some(room));
            drain_setup_messages(&mut source_receiver);
            drain_setup_messages(&mut healthy_receiver);
            while let Some(control) = target_receiver.try_recv_control().unwrap() {
                let OutboundPayload::Message(message) = control.payload else {
                    panic!("expected healthy admission control");
                };
                assert!(
                    matches!(message.as_ref(), ServerMessage::PlayerJoined { player } if player.id == healthy)
                        || matches!(message.as_ref(), ServerMessage::LobbyStateChanged { .. })
                );
            }
            tokio::task::yield_now().await;
            let mut first =
                Box::pin(server.handle_game_data(&source, serde_json::json!("first"), None, None));
            assert!(futures_util::poll!(first.as_mut()).is_pending());
            let admitted = healthy_receiver.try_recv().unwrap();
            expect_ordered_payload(OutboundPayload::Message(admitted), source, 1, 1, "first");
            assert_eq!(
                server
                    .metrics
                    .websocket_backpressure_events
                    .load(Ordering::Relaxed),
                1
            );
            let mut second = Box::pin(async {
                if binary {
                    server
                        .handle_game_data_binary(
                            &source,
                            GameDataEncoding::MessagePack,
                            Bytes::from_static(b"stale"),
                        )
                        .await;
                } else {
                    server
                        .handle_game_data(&source, serde_json::json!("stale"), None, None)
                        .await;
                }
            });
            assert!(futures_util::poll!(second.as_mut()).is_pending());
            assert_eq!(server.metrics.game_data_messages.load(Ordering::Relaxed), 2);
            assert_eq!(
                server
                    .connection_manager
                    .current_relay_stamp_in_room(&source, &room)
                    .unwrap()
                    .seq,
                1
            );
            let lifecycle = server.connection_manager.client_lifecycle(&source).unwrap();
            let released = timeout(Duration::from_secs(1), lifecycle.lock())
                .await
                .expect("an ordering wait must release the lifecycle gate");
            drop(released);
            timeout(Duration::from_secs(1), server.leave_room(&source))
                .await
                .expect("leave must progress while the old reliable tail waits");
            assert_eq!(server.get_client_room(&source).await, None);
            server
                .handle_join_room(
                    &source,
                    "relay-order".into(),
                    Some("ORDER1".into()),
                    "source".into(),
                    Some(2),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await;
            assert_eq!(server.get_client_room(&source).await, Some(room));
            assert_eq!(server.get_client_room(&target).await, Some(room));
            let stamp = server
                .connection_manager
                .current_relay_stamp_in_room(&source, &room)
                .unwrap();
            assert_eq!((stamp.epoch, stamp.seq), (2, 0));
            let mut saw_baseline = false;
            loop {
                match source_receiver.try_recv() {
                    Ok(message) => match message.as_ref() {
                        ServerMessage::RoomJoined(payload) => {
                            assert_eq!(payload.room_id, room);
                            saw_baseline = true;
                        }
                        ServerMessage::RoomLeft | ServerMessage::LobbyStateChanged { .. } => {}
                        other => panic!("unexpected source lifecycle result: {other:?}"),
                    },
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        panic!("source connection closed")
                    }
                }
            }
            assert!(saw_baseline);
            let mut terminal = false;
            let mut joined = false;
            while let Some(control) = target_receiver.try_recv_control().unwrap() {
                let OutboundPayload::Message(message) = control.payload else {
                    panic!("expected lifecycle control");
                };
                match message.as_ref() {
                    ServerMessage::PlayerLeft {
                        player_id,
                        epoch,
                        final_seq,
                    } => {
                        assert_eq!((*player_id, *epoch, *final_seq), (source, Some(1), Some(1)));
                        terminal = true;
                    }
                    ServerMessage::PlayerJoined { player } => {
                        assert_eq!(player.id, source);
                        assert_eq!(player.epoch, Some(2));
                        joined = true;
                    }
                    ServerMessage::AuthorityChanged { .. }
                    | ServerMessage::LobbyStateChanged { .. } => {}
                    other => panic!("unexpected target lifecycle control: {other:?}"),
                }
            }
            assert!(terminal && joined);
            let mut healthy_terminal = false;
            let mut healthy_joined = false;
            loop {
                match healthy_receiver.try_recv() {
                    Ok(message) => match message.as_ref() {
                        ServerMessage::PlayerLeft {
                            player_id,
                            epoch,
                            final_seq,
                        } => {
                            assert_eq!(
                                (*player_id, *epoch, *final_seq),
                                (source, Some(1), Some(1))
                            );
                            healthy_terminal = true;
                        }
                        ServerMessage::PlayerJoined { player } => {
                            assert_eq!(player.id, source);
                            assert_eq!(player.epoch, Some(2));
                            healthy_joined = true;
                        }
                        ServerMessage::AuthorityChanged { .. }
                        | ServerMessage::LobbyStateChanged { .. } => {}
                        other => panic!("unexpected healthy lifecycle result: {other:?}"),
                    },
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        panic!("healthy recipient closed")
                    }
                }
            }
            assert!(healthy_terminal && healthy_joined);
            let mut fresh =
                Box::pin(server.handle_game_data(&source, serde_json::json!("fresh"), None, None));
            assert!(futures_util::poll!(fresh.as_mut()).is_pending());
            assert_eq!(server.metrics.game_data_messages.load(Ordering::Relaxed), 3);
            let waiting_stamp = server
                .connection_manager
                .current_relay_stamp_in_room(&source, &room)
                .unwrap();
            assert_eq!((waiting_stamp.epoch, waiting_stamp.seq), (2, 0));
            assert_eq!(
                target_receiver.len(),
                1,
                "only the old prefill remains resident"
            );
            let premature_fresh = healthy_receiver.try_recv();
            assert!(matches!(
                premature_fresh,
                Err(mpsc::error::TryRecvError::Empty)
            ));
            let prefill = target_receiver.try_recv().unwrap();
            expect_ordered_payload(prefill.payload, source, 0, 0, "prefill");
            let old_tail = timeout(Duration::from_secs(1), target_receiver.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            expect_ordered_payload(old_tail.payload, source, 1, 1, "first");
            timeout(Duration::from_secs(1), first).await.unwrap();
            timeout(Duration::from_secs(1), async {
                tokio::join!(second, fresh);
            })
            .await
            .unwrap();
            let stamp = server
                .connection_manager
                .current_relay_stamp_in_room(&source, &room)
                .unwrap();
            assert_eq!(
                (stamp.epoch, stamp.seq),
                (2, 1),
                "only the fresh payload may stamp the new membership"
            );
            let fresh = target_receiver.try_recv().unwrap();
            expect_ordered_payload(fresh.payload, source, 2, 1, "fresh");
            let healthy_fresh = healthy_receiver.try_recv().unwrap();
            expect_ordered_payload(
                OutboundPayload::Message(healthy_fresh),
                source,
                2,
                1,
                "fresh",
            );
            let stale_delivery = target_receiver.try_recv();
            assert!(matches!(stale_delivery, Err(TryReceiveError::Empty)));
            let healthy_stale_delivery = healthy_receiver.try_recv();
            assert!(matches!(
                healthy_stale_delivery,
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
    }

    /// Accepted reliable fan-out survives cancellation of its sender's handler.
    #[tokio::test(start_paused = true)]
    async fn canceled_reliable_relay_completes_its_admitted_recipient_tail() {
        use crate::coordination::ClientDeliveryHandle;

        for binary in [false, true] {
            let server = create_test_server().await;
            let (sender, mut sender_rx) = register_client(&server).await;
            let (healthy, mut healthy_rx) = register_client(&server).await;
            let (slow, mut slow_setup_rx) = register_client(&server).await;
            for (player, name) in [(sender, "sender"), (healthy, "healthy"), (slow, "slow")] {
                server
                    .handle_join_room(
                        &player,
                        "canceled-relay".into(),
                        Some("CAN001".into()),
                        name.into(),
                        Some(4),
                        Some(true),
                        None,
                        None,
                        None,
                    )
                    .await;
            }
            for receiver in [&mut sender_rx, &mut healthy_rx, &mut slow_setup_rx] {
                drain_setup_messages(receiver);
            }
            let room_id = server.get_client_room(&sender).await.unwrap();
            let (slow_sender, mut slow_rx) = mpsc::channel(1);
            slow_sender
                .send(Arc::new(ServerMessage::Pong))
                .await
                .unwrap();
            let close = ConnectionCloseSignal::detached();
            server
                .message_coordinator
                .register_local_client(
                    slow,
                    Some(room_id),
                    ClientDeliveryHandle::new(slow_sender, close.clone()),
                )
                .await
                .unwrap();
            let accepted = {
                let admission = async {
                    if binary {
                        server
                            .handle_game_data_binary(
                                &sender,
                                GameDataEncoding::MessagePack,
                                Bytes::from_static(b"accepted-tail"),
                            )
                            .await;
                    } else {
                        server
                            .handle_game_data(
                                &sender,
                                serde_json::json!("accepted-tail"),
                                None,
                                None,
                            )
                            .await;
                    }
                };
                tokio::pin!(admission);
                timeout(Duration::from_secs(1), async {
                    loop {
                        assert!(futures_util::poll!(&mut admission).is_pending());
                        let received = healthy_rx.try_recv();
                        match received {
                            Ok(message) => break message,
                            Err(mpsc::error::TryRecvError::Empty) => {}
                            Err(mpsc::error::TryRecvError::Disconnected) => {
                                panic!("healthy recipient disconnected before relay admission");
                            }
                        }
                        tokio::time::advance(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("healthy leg proves fan-out admission before caller cancellation")
            };
            assert!(matches!(
                accepted.as_ref(),
                ServerMessage::GameData { .. } | ServerMessage::GameDataBinary { .. }
            ));
            assert!(matches!(
                slow_rx.recv().await.unwrap().as_ref(),
                ServerMessage::Pong
            ));
            let tail = recv(&mut slow_rx).await;
            assert_eq!(
                serde_json::to_value(tail.as_ref()).unwrap(),
                serde_json::to_value(accepted.as_ref()).unwrap()
            );
            assert_eq!(close.requested_reason(), None);
            server
                .handle_game_data(&sender, serde_json::json!("successor"), None, None)
                .await;
            let healthy_next = recv(&mut healthy_rx).await;
            let slow_next = recv(&mut slow_rx).await;
            assert_eq!(
                serde_json::to_value(slow_next.as_ref()).unwrap(),
                serde_json::to_value(healthy_next.as_ref()).unwrap()
            );
            assert_eq!(close.requested_reason(), None);
        }
    }

    /// #1555: delayed metadata cannot modify an unrouted reconnect seat.
    #[tokio::test]
    async fn peer_metadata_refuses_a_pruned_route_after_the_room_gate() {
        let server = create_test_server().await;
        let (player, mut receiver) = register_client(&server).await;
        server
            .handle_join_room(
                &player,
                "metadata-route".into(),
                Some("META01".into()),
                "host".into(),
                Some(2),
                Some(true),
                None,
                None,
                None,
            )
            .await;
        let room_id = server.get_client_room(&player).await.unwrap();
        loop {
            match receiver.try_recv() {
                Ok(message) => assert!(matches!(
                    message.as_ref(),
                    ServerMessage::RoomJoined(_)
                        | ServerMessage::PlayerJoined { .. }
                        | ServerMessage::LobbyStateChanged { .. }
                )),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(error) => panic!("metadata setup receiver closed: {error}"),
            }
        }
        let guard = server
            .message_coordinator
            .lock_room_event_mutation(&room_id)
            .await;
        let task = {
            let server = server.clone();
            tokio::spawn(async move {
                server
                    .handle_provide_connection_info(
                        &player,
                        ConnectionInfo::Direct {
                            host: "127.0.0.1".into(),
                            port: 7777,
                        },
                    )
                    .await;
            })
        };
        let lifecycle = server.connection_manager.client_lifecycle(&player).unwrap();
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
        .expect("metadata must reach its room-gate wait");
        server
            .message_coordinator
            .unregister_local_client(&player)
            .await
            .unwrap();
        let before = server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap();
        drop(guard);
        task.await.unwrap();
        let after = server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            after.players[&player].connection_info.is_none(),
            "unrouted metadata must not alter the retained reconnect seat"
        );
        assert_eq!(after.last_activity, before.last_activity);
    }

    /// A registered client that never joined a room previously had its JSON
    /// game data vanish without any response: impossible to distinguish from
    /// "relayed". Every sibling surface (ProvideConnectionInfo, Signal,
    /// Authority) replies NOT_IN_ROOM; the data lanes now match (#396 sweep).
    #[tokio::test(start_paused = true)]
    async fn roomless_text_and_binary_game_data_reply_not_in_room() {
        let server = create_test_server().await;
        let (player, mut rx) = register_client(&server).await;

        server
            .handle_game_data(&player, serde_json::json!("payload"), None, None)
            .await;
        expect_error(recv(&mut rx).await, ErrorCode::NotInRoom);

        server
            .handle_game_data_binary(
                &player,
                GameDataEncoding::MessagePack,
                Bytes::from_static(b"payload"),
            )
            .await;
        expect_error(recv(&mut rx).await, ErrorCode::NotInRoom);
    }

    // Regression #1119: leave preserves the connection lifecycle.
    #[tokio::test(start_paused = true)]
    #[cfg(signal_fish_repository_tests)]
    async fn gameplay_queued_behind_leave_rejects_without_charging_relay_bytes() {
        for binary in [false, true] {
            let server = create_test_server().await;
            let (player, mut rx) = register_client(&server).await;
            server
                .handle_join_room(
                    &player,
                    "queued-leave".to_string(),
                    Some("QUE001".to_string()),
                    "player".to_string(),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await;
            let room_id = server.get_client_room(&player).await.unwrap();
            match recv(&mut rx).await.as_ref() {
                ServerMessage::RoomJoined(payload) => {
                    assert_eq!(payload.room_id, room_id);
                    assert_eq!(payload.player_id, player);
                    assert_eq!(payload.room_code, "QUE001");
                    assert_eq!(payload.current_players.len(), 1);
                    assert_eq!(payload.current_players[0].id, player);
                    assert!(!payload.current_players[0].is_ready);
                    assert!(payload.ready_players.is_empty());
                }
                other => panic!("expected the initial room snapshot, got {other:?}"),
            }
            match recv(&mut rx).await.as_ref() {
                ServerMessage::LobbyStateChanged {
                    lobby_state,
                    ready_players,
                    all_ready,
                } => {
                    assert_eq!(*lobby_state, crate::protocol::LobbyState::Lobby);
                    assert!(ready_players.is_empty());
                    assert!(!all_ready);
                }
                other => panic!("expected the initial lobby transition, got {other:?}"),
            }
            match rx.try_recv() {
                Err(mpsc::error::TryRecvError::Empty) => {}
                Err(error) => panic!("join closed the channel: {error}"),
                Ok(message) => panic!("unexpected extra join message: {message:?}"),
            }

            let lifecycle = server.connection_manager.client_lifecycle(&player).unwrap();
            let guard = lifecycle.lock().await;
            let previous = lifecycle.lock_attempt_count_for_test();
            let leave_server = Arc::clone(&server);
            let leave = tokio::spawn(async move { leave_server.leave_room(&player).await });
            timeout(
                Duration::from_secs(1),
                lifecycle.wait_for_lock_attempt_after_for_test(previous),
            )
            .await
            .expect("leave queues first on the lifecycle gate");

            let gameplay = async {
                if binary {
                    server
                        .handle_game_data_binary(
                            &player,
                            GameDataEncoding::MessagePack,
                            Bytes::from_static(b"payload"),
                        )
                        .await;
                } else {
                    server
                        .handle_game_data(&player, serde_json::json!("payload"), None, None)
                        .await;
                }
            };
            tokio::pin!(gameplay);
            assert!(futures_util::poll!(&mut gameplay).is_pending());
            drop(guard);
            timeout(Duration::from_secs(1), leave)
                .await
                .expect("leave finishes")
                .expect("leave task succeeds");
            timeout(Duration::from_secs(1), gameplay)
                .await
                .expect("queued gameplay finishes");

            assert!(matches!(
                recv(&mut rx).await.as_ref(),
                ServerMessage::RoomLeft
            ));
            assert_eq!(
                server.metrics().snapshot().await.players.relay_bytes_total,
                0,
                "roomless gameplay must not charge relay bytes; binary={binary}"
            );
            /* Whole-window reservations catch charges even when accounting
             * omits the stale frame. */
            server
                .rate_limiter
                .check_relay_bytes(
                    &player,
                    server.config.rate_limit_config.max_relay_bytes,
                    None,
                )
                .await
                .expect("queued roomless frame leaves the sender budget intact");
            server
                .rate_limiter
                .check_room_relay_bytes(
                    &room_id,
                    server.config.rate_limit_config.max_room_relay_bytes,
                )
                .await
                .expect("queued roomless frame leaves the old room budget intact");
            expect_error(recv(&mut rx).await, ErrorCode::NotInRoom);
        }
    }

    /// A pre-v3 sender supplying delivery metadata trips the legacy-lane
    /// guard (`class.is_none() && key.is_none()`); before this pin nothing
    /// asserted it, so reordering or deleting the arm survived silently.
    #[tokio::test(start_paused = true)]
    async fn pre_v3_sender_with_delivery_metadata_rejects_invalid_delivery_class() {
        let server = create_test_server().await;
        let (player, mut rx) = register_client(&server).await;
        assert!(
            !server.client_supports_v3(&player),
            "default registration negotiates below v3"
        );

        // The gate for pre-v3 senders is total metadata omission; drive both
        // shapes through it. `(Some(Latest), Some(7))` is even the v3-legal
        // pairing — below v3 it must still be rejected outright.
        server
            .handle_game_data(
                &player,
                serde_json::json!(1),
                Some(DeliveryClass::Latest),
                Some(7),
            )
            .await;
        expect_error(recv(&mut rx).await, ErrorCode::InvalidDeliveryClass);
        server
            .handle_game_data(
                &player,
                serde_json::json!(1),
                Some(DeliveryClass::Reliable),
                None,
            )
            .await;
        expect_error(recv(&mut rx).await, ErrorCode::InvalidDeliveryClass);
    }

    /// The legacy-metadata store reports success only through absence of
    /// error. When the durable membership row vanished between room
    /// resolution and the write (teardown race), the update used to land as
    /// `Ok(false)` and pass silently — indistinguishable from stored, so the
    /// player's peers would boot with stale/missing handoff data. It must
    /// surface INTERNAL_ERROR like any other failed persistence (#396).
    #[tokio::test(start_paused = true)]
    async fn provide_connection_info_on_vanished_membership_surfaces_internal_error() {
        let server = create_test_server().await;
        let (player, mut rx) = register_client(&server).await;

        server
            .handle_join_room(
                &player,
                "honesty-sweep".to_string(),
                Some("HNS001".to_string()),
                "player".to_string(),
                None,
                None,
                None,
                None,
                None,
            )
            .await;
        let room_id = server
            .get_client_room(&player)
            .await
            .expect("join routes the client into a room");

        // Join traffic is fully enqueued once `handle_join_room` returns, so
        // draining what is present is deterministic; every popped frame must
        // be an expected join/roster bookkeeping variant.
        loop {
            match rx.try_recv() {
                Ok(message) => match message.as_ref() {
                    ServerMessage::RoomJoined(_)
                    | ServerMessage::PlayerJoined { .. }
                    | ServerMessage::LobbyStateChanged { .. } => {}
                    other => panic!("unexpected pre-scenario frame {other:?}"),
                },
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(err) => panic!("channel closed while draining join traffic: {err}"),
            }
        }

        let vanished_row = server
            .database()
            .remove_player_from_room(&room_id, &player)
            .await
            .expect("membership row exists before removal");
        assert!(vanished_row.is_some(), "joined player owns a roster row");

        let info = ConnectionInfo::Direct {
            host: "127.0.0.1".to_string(),
            port: 7777,
        };
        server
            .handle_provide_connection_info(&player, info.clone())
            .await;
        expect_error(recv(&mut rx).await, ErrorCode::InternalError);

        // Healthy sibling: intact membership stores silently, with the value
        // observable in the roster row (no false-positive from the fix).
        server
            .database()
            .add_player_to_room(
                &room_id,
                crate::protocol::PlayerInfo {
                    id: player,
                    name: "player".to_string(),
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
            .expect("row restore succeeds");
        server.handle_provide_connection_info(&player, info).await;
        assert_silent(&mut rx).await;
        let players = server
            .database()
            .get_room_players(&room_id)
            .await
            .expect("roster readable");
        let stored = players
            .iter()
            .find(|p| p.id == player)
            .and_then(|p| p.connection_info.as_deref());
        let matches_direct = match stored {
            Some(ConnectionInfo::Direct { host, port }) => host == "127.0.0.1" && *port == 7777,
            _ => false,
        };
        assert!(
            matches_direct,
            "healthy write lands and persists: {stored:?}"
        );
    }

    /// An old connection's metadata write must finish before that player can
    /// leave and rejoin with a fresh seat. Otherwise the old endpoint lands in
    /// the new roster row and can be handed to peers at game start.
    #[tokio::test(start_paused = true)]
    async fn old_connection_info_cannot_overwrite_rejoined_seat() {
        let database = Arc::new(InMemoryDatabase::new());
        database.initialize().await.expect("database initializes");
        let server = crate::server::room_service_tests::create_test_server_with_message_coordinator_and_lock(
            ServerConfig::default(),
            Arc::new(InMemoryMessageCoordinator::new()),
            Arc::new(InMemoryDistributedLock::new()),
            database.clone(),
        )
        .await;
        let (creator, _creator_rx) = register_client(&server).await;
        let (player, _player_rx) = register_client(&server).await;
        for (id, name) in [(creator, "creator"), (player, "player")] {
            server
                .handle_join_room(
                    &id,
                    "stale-endpoint".to_string(),
                    Some("STALE1".to_string()),
                    name.to_string(),
                    Some(3),
                    None,
                    None,
                    None,
                    None,
                )
                .await;
        }
        let room_id = server
            .get_client_room(&player)
            .await
            .expect("player joined");

        database.pause_next_update_player_connection_info_for_test();
        let old_server = Arc::clone(&server);
        let old_write = tokio::spawn(async move {
            old_server
                .handle_provide_connection_info(
                    &player,
                    ConnectionInfo::Direct {
                        host: "old-endpoint".to_string(),
                        port: 7777,
                    },
                )
                .await;
        });
        database
            .wait_for_update_player_connection_info_for_test()
            .await;

        let transition_server = Arc::clone(&server);
        let (transition_started, started) = tokio::sync::oneshot::channel();
        let mut transition = tokio::spawn(async move {
            transition_started
                .send(())
                .expect("transition start observed");
            transition_server.leave_room(&player).await;
            transition_server
                .handle_join_room(
                    &player,
                    "stale-endpoint".to_string(),
                    Some("STALE1".to_string()),
                    "player".to_string(),
                    Some(3),
                    None,
                    None,
                    None,
                    None,
                )
                .await;
        });
        started.await.expect("transition task started");
        let completed_early = timeout(Duration::from_millis(100), &mut transition).await;
        database.release_update_player_connection_info_for_test();
        old_write.await.expect("old metadata task completes");
        match completed_early {
            Ok(result) => result.expect("leave and rejoin task completes"),
            Err(_) => transition.await.expect("leave and rejoin task completes"),
        }
        let players = database
            .get_room_players(&room_id)
            .await
            .expect("roster readable");
        let rejoined = players
            .iter()
            .find(|entry| entry.id == player)
            .expect("player rejoined");
        assert!(
            rejoined.connection_info.is_none(),
            "the new seat must not inherit the old connection's endpoint: {rejoined:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Peer-metadata admission cap (issue #524) and the sender-side relay byte
// budget (issue #519).
// ---------------------------------------------------------------------------

mod admission_and_budget {
    use super::*;
    use crate::config::{
        CoordinationConfig, MetricsConfig, ProtocolConfig, RelayTypeConfig, SessionConfig,
        TransportSecurityConfig, TurnConfig,
    };
    use crate::coordination::ConnectionCloseSignal;
    use crate::database::DatabaseConfig;
    use crate::protocol::{ConnectionInfo, RoomId};
    use crate::server::{EnhancedGameServer, ServerConfig};
    use std::net::SocketAddr;

    static PORT: AtomicU64 = AtomicU64::new(59_600);

    fn next_addr() -> SocketAddr {
        let port = PORT.fetch_add(1, Ordering::Relaxed);
        format!("127.0.0.1:{port}").parse().expect("valid addr")
    }

    /// Build a test server whose `ServerConfig` is visible to the caller's
    /// mutation closure (e.g. `config.rate_limit_config.max_relay_bytes = …`).
    async fn server_with_config(mutate: impl FnOnce(&mut ServerConfig)) -> Arc<EnhancedGameServer> {
        let mut config = ServerConfig::default();
        mutate(&mut config);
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

    async fn register_client(
        server: &EnhancedGameServer,
    ) -> (PlayerId, mpsc::Receiver<Arc<ServerMessage>>) {
        let (sender, receiver) = mpsc::channel(16);
        let player_id = server
            .connection_manager
            .register_client(
                sender,
                ConnectionCloseSignal::detached(),
                next_addr(),
                server.instance_id,
            )
            .await
            .expect("client registration succeeds");
        (player_id, receiver)
    }

    async fn recv(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) -> Arc<ServerMessage> {
        timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("channel still open")
            .expect("message present")
    }

    fn expect_error(message: Arc<ServerMessage>, expected: ErrorCode) {
        match &*message {
            ServerMessage::Error {
                message,
                error_code,
            } => {
                assert_eq!(
                    *error_code,
                    Some(expected),
                    "error code mismatch: {message}"
                );
            }
            other => panic!("expected an Error frame, got {other:?}"),
        }
    }

    fn assert_silent(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>, context: &str) {
        match receiver.try_recv() {
            Ok(message) => panic!("{context}: unexpected message {message:?}"),
            Err(mpsc::error::TryRecvError::Empty) => {}
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("{context}: channel closed")
            }
        }
    }

    /// Like [`recv`], with a generous ceiling for tests whose real-time
    /// behavior must stay deterministic under Miri's 10-50x interpretation
    /// slowdown (the shared 1 s ceiling is tuned for native latency).
    async fn recv_relaxed(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) -> Arc<ServerMessage> {
        timeout(Duration::from_secs(60), receiver.recv())
            .await
            .expect("channel still open")
            .expect("message present")
    }

    /// Join `players` into one shared room, draining each player's join
    /// bookkeeping frames so later receive assertions start from a quiet
    /// channel.
    async fn join_shared_room(
        server: &Arc<EnhancedGameServer>,
        mut players: Vec<(&PlayerId, &mut mpsc::Receiver<Arc<ServerMessage>>)>,
    ) -> RoomId {
        // Six-character code (the default `protocol.room_code_length`).
        let room_code = format!("P{:05x}", next_addr().port());
        let mut room_id = None;
        for (index, (player, _)) in players.iter().enumerate() {
            server
                .handle_join_room(
                    player,
                    "admission-budget".to_string(),
                    Some(room_code.clone()),
                    format!("player-{index}"),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await;
            if room_id.is_none() {
                room_id = server.get_client_room(player).await;
            }
        }
        for (_, rx) in players.iter_mut() {
            loop {
                match rx.try_recv() {
                    Ok(message) => match message.as_ref() {
                        ServerMessage::RoomJoined(_)
                        | ServerMessage::PlayerJoined { .. }
                        | ServerMessage::LobbyStateChanged { .. }
                        | ServerMessage::SpectatorJoined { .. } => {}
                        other => panic!("unexpected join bookkeeping frame {other:?}"),
                    },
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(err) => panic!("channel closed while draining join traffic: {err}"),
                }
            }
        }
        room_id.expect("join routes clients into a room")
    }

    /// `ConnectionInfo` entries above `security.max_connection_info_bytes`
    /// (configured here to 16 bytes) are rejected with `MESSAGE_TOO_LARGE`
    /// and never stored, so a full roster of oversized entries can no longer
    /// push `GameStarting.peer_connections` past the outbound cap and close
    /// every recipient (#524 eviction primitive).
    #[tokio::test(start_paused = true)]
    async fn oversized_connection_info_is_rejected_and_not_stored() {
        let server = server_with_config(|config| {
            // 64 bytes: the test's oversized Direct entry (~74 bytes of
            // canonical JSON) must trip the cap while the healthy small
            // entry (~37 bytes) stays under it.
            config.max_connection_info_bytes = 64;
        })
        .await;
        let (player, mut rx) = register_client(&server).await;
        server
            .handle_join_room(
                &player,
                "admission-budget".to_string(),
                Some("OCI001".to_string()),
                "player".to_string(),
                None,
                None,
                None,
                None,
                None,
            )
            .await;
        let room_id = server
            .get_client_room(&player)
            .await
            .expect("join routes the client into a room");
        loop {
            match rx.try_recv() {
                Ok(message) => match message.as_ref() {
                    ServerMessage::RoomJoined(_)
                    | ServerMessage::PlayerJoined { .. }
                    | ServerMessage::LobbyStateChanged { .. } => {}
                    other => panic!("unexpected join bookkeeping frame {other:?}"),
                },
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(err) => panic!("channel closed while draining join traffic: {err}"),
            }
        }

        let oversized = ConnectionInfo::Direct {
            host: "host-name-longer-than-sixteen-bytes".to_string(),
            port: 7777,
        };
        server
            .handle_provide_connection_info(&player, oversized.clone())
            .await;
        expect_error(recv(&mut rx).await, ErrorCode::MessageTooLarge);

        let players = server
            .database()
            .get_room_players(&room_id)
            .await
            .expect("roster readable");
        let stored = players
            .iter()
            .find(|p| p.id == player)
            .and_then(|p| p.connection_info.as_ref());
        assert!(
            stored.is_none(),
            "an oversized entry must not be stored: {stored:?}"
        );

        // A small entry below the cap still stores silently (the healthy
        // path keeps working).
        server
            .handle_provide_connection_info(
                &player,
                ConnectionInfo::Direct {
                    host: "h".to_string(),
                    port: 1,
                },
            )
            .await;
        match timeout(Duration::from_millis(100), rx.recv()).await {
            Err(_) => {}
            Ok(Some(message)) => panic!("expected silence, got {message:?}"),
            Ok(None) => panic!("channel closed while checking for silence"),
        }
    }

    /// #2313: a refused connection-info reply must release its source when
    /// close wins the reply wait.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn closing_socket_releases_a_refused_connection_info_reply_wait() {
        let server = server_with_config(|_| {}).await;
        let (source, mut replies) = register_client(&server).await;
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
        let backpressure = &server.metrics.websocket_backpressure_events;
        let before = backpressure.load(Ordering::Acquire);
        let dropped = &server.metrics.websocket_messages_dropped;
        let dropped_before = dropped.load(Ordering::Acquire);
        let info = ConnectionInfo::Direct {
            host: "127.0.0.1".to_string(),
            port: 7777,
        };
        let mut dispatch = Box::pin(server.handle_provide_connection_info(&source, info));
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        timeout(Duration::from_secs(1), async {
            while backpressure.load(Ordering::Acquire) == before {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("connection-info refusal must reach the full reply queue");
        assert!(server
            .connection_manager
            .request_close_for(&source, crate::coordination::CloseReason::ActivityTimeout));
        timeout(Duration::from_millis(10), &mut dispatch)
            .await
            .expect("close releases dispatch while the queue is full");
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
            "a closed source must receive no stale connection-info refusal"
        );
        timeout(Duration::from_secs(1), async {
            while dropped.load(Ordering::Acquire) == dropped_before {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("refused connection-info delivery finishes after close");
        let late = replies.try_recv();
        assert!(
            matches!(late, Err(mpsc::error::TryRecvError::Empty)),
            "no connection-info refusal arrives after capacity frees: {late:?}"
        );
    }

    /// #2313: an open source still receives its connection-info refusal after
    /// capacity frees.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn open_socket_receives_a_refused_connection_info_reply_after_capacity_frees() {
        let server = server_with_config(|_| {}).await;
        let (source, mut replies) = register_client(&server).await;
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
        let backpressure = &server.metrics.websocket_backpressure_events;
        let before = backpressure.load(Ordering::Acquire);
        let info = ConnectionInfo::Direct {
            host: "127.0.0.1".to_string(),
            port: 7777,
        };
        let mut dispatch = Box::pin(server.handle_provide_connection_info(&source, info));
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        timeout(Duration::from_secs(1), async {
            while backpressure.load(Ordering::Acquire) == before {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("connection-info refusal must reach the full reply queue");
        let first = replies.try_recv().expect("queued frame");
        assert!(matches!(first.as_ref(), ServerMessage::Pong));
        timeout(Duration::from_secs(1), &mut dispatch)
            .await
            .expect("open source refusal completes after capacity frees");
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
        expect_error(
            Arc::clone(queued.last().expect("refusal frame")),
            ErrorCode::NotInRoom,
        );
        let _guard = timeout(Duration::from_millis(10), lifecycle.lock())
            .await
            .expect("open source lifecycle released after dispatch");
    }

    /// The relay byte budget (#519) rejects an over-budget binary frame with
    /// `RATE_LIMIT_EXCEEDED`, relays nothing to the room-mate, and attributes
    /// both the rejection and the accepted bytes. After the fixed window
    /// elapses the sender can relay again.
    #[tokio::test(start_paused = true)]
    async fn relay_byte_budget_rejects_over_budget_frames_and_recovers() {
        // 64 KiB default window is too big for a snappy test; use 1000 bytes
        // and a 100 ms window.
        let server = server_with_config(|config| {
            config.rate_limit_config.max_relay_bytes = 1000;
            config.rate_limit_config.time_window = Duration::from_millis(100);
        })
        .await;
        let (sender, mut sender_rx) = register_client(&server).await;
        let (peer, mut peer_rx) = register_client(&server).await;
        join_shared_room(
            &server,
            vec![(&sender, &mut sender_rx), (&peer, &mut peer_rx)],
        )
        .await;

        // First frame fits the budget and is relayed to the peer only.
        server
            .handle_game_data_binary(
                &sender,
                GameDataEncoding::MessagePack,
                Bytes::from_static(b"within-budget"),
            )
            .await;
        match recv(&mut peer_rx).await.as_ref() {
            ServerMessage::GameDataBinary { payload, .. } => {
                assert_eq!(payload.as_ref(), b"within-budget");
            }
            other => panic!("expected relayed binary game data, got {other:?}"),
        }

        // A frame that would exceed the remaining budget is rejected and
        // relays nothing.
        let fat_frame = vec![0u8; 2000];
        server
            .handle_game_data_binary(
                &sender,
                GameDataEncoding::MessagePack,
                Bytes::from(fat_frame.clone()),
            )
            .await;
        expect_error(recv(&mut sender_rx).await, ErrorCode::RateLimitExceeded);
        match timeout(Duration::from_millis(100), peer_rx.recv()).await {
            Err(_) => {}
            Ok(Some(message)) => panic!("over-budget frame must not relay, got {message:?}"),
            Ok(None) => panic!("peer channel closed while checking for silence"),
        }

        let snapshot = server.metrics().snapshot().await;
        assert_eq!(
            snapshot.rate_limiting.relay_bandwidth_rejections, 1,
            "the over-budget frame is attributed exactly once"
        );
        assert_eq!(
            snapshot.players.relay_bytes_total,
            bytes::Bytes::from_static(b"within-budget").len() as u64,
            "only admitted bytes are accounted"
        );

        // The rejected frame also did not consume budget: after the window
        // resets the sender's full budget (1000 bytes) is available again —
        // exactly enough for the recovery frame below.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let recovery_frame = vec![0u8; 1000];
        server
            .handle_game_data_binary(
                &sender,
                GameDataEncoding::MessagePack,
                Bytes::from(recovery_frame),
            )
            .await;
        match recv(&mut peer_rx).await.as_ref() {
            ServerMessage::GameDataBinary { payload, .. } => assert_eq!(payload.len(), 1000),
            other => panic!("expected relayed binary game data after window reset, got {other:?}"),
        }
    }

    /// The text lane shares the single relay byte budget: over-budget JSON
    /// game data is rejected with `RATE_LIMIT_EXCEEDED` without relaying.
    #[tokio::test(start_paused = true)]
    async fn relay_byte_budget_covers_the_text_lane() {
        let server = server_with_config(|config| {
            config.rate_limit_config.max_relay_bytes = 1;
            config.rate_limit_config.time_window = Duration::from_millis(100);
        })
        .await;
        let (sender, mut sender_rx) = register_client(&server).await;
        let (peer, mut peer_rx) = register_client(&server).await;
        join_shared_room(
            &server,
            vec![(&sender, &mut sender_rx), (&peer, &mut peer_rx)],
        )
        .await;

        server
            .handle_game_data(
                &sender,
                serde_json::json!("any payload consumes the budget"),
                None,
                None,
            )
            .await;
        expect_error(recv(&mut sender_rx).await, ErrorCode::RateLimitExceeded);
        match timeout(Duration::from_millis(100), peer_rx.recv()).await {
            Err(_) => {}
            Ok(Some(message)) => panic!("over-budget frame must not relay, got {message:?}"),
            Ok(None) => panic!("peer channel closed while checking for silence"),
        }
    }

    /// The per-room aggregate ceiling (#530) bounds many individually
    /// under-budget senders: once their joint submit volume exhausts the
    /// room's window, further frames are rejected with `RATE_LIMIT_EXCEEDED`
    /// on their own lane (`relay_room_bandwidth_rejections`), relay nothing,
    /// and leave the sender-budget charge the frame committed. Window-reset
    /// recovery for the room ceiling is pinned deterministically (paused
    /// time) at the limiter level, so this handler test uses a 60 s window —
    /// effectively frozen for its duration — and generous receive ceilings:
    /// Miri interprets this suite 10-50x slower than native, and a real-time
    /// window plus short receive deadlines would be flaky under it.
    #[tokio::test(start_paused = true)]
    async fn room_relay_byte_budget_bounds_joint_senders() {
        // Each sender's own budget (1000 bytes) stays far above every frame
        // used here; only the room ceiling (1200 bytes) can reject. The
        // allowlisted tiered context pins the attribution ordering: admitted
        // bytes are attributed per app only AFTER the room ceiling admitted
        // the frame (issue #530).
        let server = server_with_config(|config| {
            config.app_id_allowlist_enabled = true;
            config.rate_limit_config.max_relay_bytes = 1000;
            config.rate_limit_config.max_room_relay_bytes = 1200;
            config.rate_limit_config.time_window = Duration::from_secs(60);
        })
        .await;
        let (sender_a, mut sender_a_rx) = register_client(&server).await;
        let (sender_b, mut sender_b_rx) = register_client(&server).await;
        let (peer, mut peer_rx) = register_client(&server).await;
        let app_id = uuid::Uuid::new_v4();
        let tiered_context = crate::auth::middleware::AppContext {
            id: app_id,
            name: "Tiered".to_string(),
            organization: None,
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: None,
            max_relay_bytes: None,
            require_connect_token: None,
            rate_limits: crate::auth::middleware::RateLimits {
                per_minute: 1000,
                per_hour: 60_000,
                per_day: 1_440_000,
            },
        };
        for player in [&sender_a, &sender_b, &peer] {
            server.set_client_app_context(player, tiered_context.clone());
        }
        join_shared_room(
            &server,
            vec![
                (&sender_a, &mut sender_a_rx),
                (&sender_b, &mut sender_b_rx),
                (&peer, &mut peer_rx),
            ],
        )
        .await;

        // Joint submits fill the room's 1200-byte window (600 + 600). The
        // fan-out excludes only the sending connection, so each member
        // receives the other senders' frames.
        for sender in [&sender_a, &sender_b] {
            server
                .handle_game_data_binary(
                    sender,
                    GameDataEncoding::MessagePack,
                    Bytes::from(vec![0u8; 600]),
                )
                .await;
        }
        for rx in [&mut sender_a_rx, &mut sender_b_rx] {
            match recv_relaxed(rx).await.as_ref() {
                ServerMessage::GameDataBinary { payload, .. } => assert_eq!(payload.len(), 600),
                other => panic!("expected the peer sender's relayed frame, got {other:?}"),
            }
        }
        for _ in 0..2 {
            match recv_relaxed(&mut peer_rx).await.as_ref() {
                ServerMessage::GameDataBinary { payload, .. } => assert_eq!(payload.len(), 600),
                other => panic!("expected the relayed frame, got {other:?}"),
            }
        }

        // The next frame fits every sender budget but exhausts the room
        // ceiling: rejected, unrelayed, and attributed on its own lane.
        server
            .handle_game_data_binary(
                &sender_a,
                GameDataEncoding::MessagePack,
                Bytes::from(vec![0u8; 1]),
            )
            .await;
        expect_error(
            recv_relaxed(&mut sender_a_rx).await,
            ErrorCode::RateLimitExceeded,
        );
        let snapshot = server.metrics().snapshot().await;
        assert_eq!(
            snapshot.rate_limiting.relay_room_bandwidth_rejections, 1,
            "the room-ceiling rejection is attributed on its own lane"
        );
        assert_eq!(
            snapshot.rate_limiting.relay_bandwidth_rejections, 0,
            "no sender budget rejected anything"
        );
        assert_eq!(
            snapshot.players.relay_bytes_total, 1200,
            "only admitted bytes are accounted"
        );
        assert_eq!(
            snapshot.players.app_relay_bytes.get(&app_id),
            Some(&1200),
            "per-app attribution runs after the room ceiling admitted each frame: \
             the rejected 1-byte submit is attributed nowhere"
        );
        // The room-ceiling rejection retains the sender charge the frame
        // already committed: sender A's window shows 600 admitted + the
        // 1-byte rejected submit.
        assert_eq!(
            server
                .rate_limiter
                .get_player_stats(&sender_a)
                .await
                .expect("sender A stats entry exists")
                .relay_bytes,
            601,
            "a room-ceiling rejection retains the sender-budget charge"
        );
    }

    /// Per-app relay budget override (#530, handler level): an allowlisted
    /// app's tighter override bounds each of that app's senders below the
    /// server-wide budget, admitted bytes are attributed to the app (and
    /// only admitted bytes), and a sender without an override keeps the
    /// global budget.
    #[tokio::test(start_paused = true)]
    async fn per_app_relay_budget_override_bounds_the_apps_senders_and_attracts_their_bytes() {
        use crate::auth::middleware::{AppContext, RateLimits};

        let app_id = uuid::Uuid::new_v4();
        // Global sender budget 1000; the app override tightens it to 300.
        let server = server_with_config(|config| {
            config.app_id_allowlist_enabled = true;
            config.rate_limit_config.max_relay_bytes = 1000;
            config.rate_limit_config.max_room_relay_bytes = 100_000;
            config.rate_limit_config.time_window = Duration::from_secs(60);
        })
        .await;
        let tiered_context = AppContext {
            id: app_id,
            name: "Trial Tier".to_string(),
            organization: None,
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: None,
            max_relay_bytes: Some(300),
            require_connect_token: None,
            rate_limits: RateLimits {
                per_minute: 1000,
                per_hour: 60_000,
                per_day: 1_440_000,
            },
        };
        let default_context = AppContext {
            id: uuid::Uuid::new_v4(),
            name: "Untiered".to_string(),
            organization: None,
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: None,
            max_relay_bytes: None,
            require_connect_token: None,
            rate_limits: RateLimits {
                per_minute: 1000,
                per_hour: 60_000,
                per_day: 1_440_000,
            },
        };

        let (sender_a, mut sender_a_rx) = register_client(&server).await;
        let (sender_b, mut sender_b_rx) = register_client(&server).await;
        let (untiered, mut untiered_rx) = register_client(&server).await;
        let (peer, mut peer_rx) = register_client(&server).await;
        for (player, context) in [
            (&sender_a, &tiered_context),
            (&sender_b, &tiered_context),
            (&peer, &tiered_context),
            (&untiered, &default_context),
        ] {
            server.set_client_app_context(player, context.clone());
        }
        // App-scoped room admission (#520) keeps same-app members together,
        // so the untiered sender exercises its global budget from its own
        // room; sender budgets are per-sender and room-independent.
        join_shared_room(
            &server,
            vec![
                (&sender_a, &mut sender_a_rx),
                (&sender_b, &mut sender_b_rx),
                (&peer, &mut peer_rx),
            ],
        )
        .await;
        join_shared_room(&server, vec![(&untiered, &mut untiered_rx)]).await;

        // The override bounds each of the app's senders individually at 300
        // bytes (it replaces the budget value, it is not a shared pool):
        // sender A fills his window exactly, his 1-byte follow-up is
        // rejected, and sender B gets his own 300-byte window under the same
        // app identity.
        server
            .handle_game_data_binary(
                &sender_a,
                GameDataEncoding::MessagePack,
                Bytes::from(vec![0u8; 300]),
            )
            .await;
        server
            .handle_game_data_binary(
                &sender_a,
                GameDataEncoding::MessagePack,
                Bytes::from(vec![0u8; 1]),
            )
            .await;
        server
            .handle_game_data_binary(
                &sender_b,
                GameDataEncoding::MessagePack,
                Bytes::from(vec![0u8; 300]),
            )
            .await;
        server
            .handle_game_data_binary(
                &sender_b,
                GameDataEncoding::MessagePack,
                Bytes::from(vec![0u8; 1]),
            )
            .await;
        // Sender A: B's relayed frame, then the error for his own rejected
        // follow-up. Sender B: A's relayed frame, then the error for his own
        // rejected follow-up. The peer sees both admitted frames.
        expect_error(
            recv_relaxed(&mut sender_a_rx).await,
            ErrorCode::RateLimitExceeded,
        );
        match recv_relaxed(&mut sender_a_rx).await.as_ref() {
            ServerMessage::GameDataBinary { payload, .. } => assert_eq!(payload.len(), 300),
            other => panic!("expected sender B's relayed frame, got {other:?}"),
        }
        match recv_relaxed(&mut sender_b_rx).await.as_ref() {
            ServerMessage::GameDataBinary { payload, .. } => assert_eq!(payload.len(), 300),
            other => panic!("expected sender A's relayed frame, got {other:?}"),
        }
        expect_error(
            recv_relaxed(&mut sender_b_rx).await,
            ErrorCode::RateLimitExceeded,
        );
        match recv_relaxed(&mut peer_rx).await.as_ref() {
            ServerMessage::GameDataBinary { payload, .. } => assert_eq!(payload.len(), 300),
            other => panic!("expected a relayed frame, got {other:?}"),
        }
        match recv_relaxed(&mut peer_rx).await.as_ref() {
            ServerMessage::GameDataBinary { payload, .. } => assert_eq!(payload.len(), 300),
            other => panic!("expected a relayed frame, got {other:?}"),
        }

        let snapshot = server.metrics().snapshot().await;
        assert_eq!(
            snapshot.rate_limiting.relay_bandwidth_rejections, 2,
            "each tiered sender's over-override frame lands on the sender-budget lane"
        );
        assert_eq!(
            snapshot.players.relay_bytes_total, 600,
            "only admitted bytes are accounted server-wide"
        );
        assert_eq!(
            snapshot.players.app_relay_bytes.get(&app_id),
            Some(&600),
            "admitted bytes are attributed to the sending application"
        );
        assert_eq!(
            snapshot.players.app_relay_bytes.len(),
            1,
            "only the tiered app carries attributed bytes"
        );

        // The untiered sender keeps the global 1000-byte budget: 1000
        // admitted, then rejected.
        server
            .handle_game_data_binary(
                &untiered,
                GameDataEncoding::MessagePack,
                Bytes::from(vec![0u8; 1000]),
            )
            .await;
        server
            .handle_game_data_binary(
                &untiered,
                GameDataEncoding::MessagePack,
                Bytes::from(vec![0u8; 1]),
            )
            .await;
        expect_error(
            recv_relaxed(&mut untiered_rx).await,
            ErrorCode::RateLimitExceeded,
        );
        let snapshot = server.metrics().snapshot().await;
        assert_eq!(
            snapshot.players.app_relay_bytes.get(&app_id),
            Some(&600),
            "a rejected frame is never attributed to an app"
        );
        assert_eq!(
            snapshot.players.app_relay_bytes.len(),
            2,
            "every allowlisted app is attributed (billing needs per-tenant totals, \
             override or not): the untiered sender's admitted 1000 bytes count \
             under its own app against the global budget"
        );
        assert_eq!(snapshot.rate_limiting.relay_bandwidth_rejections, 3);
        assert_eq!(snapshot.players.relay_bytes_total, 1600);
    }

    /// Open-mode application identity is a client-chosen label: relay
    /// budgets and attribution must ignore any context payload, so a
    /// spoofed override can neither raise the budget nor fabricate a
    /// per-app billing series (#530).
    #[tokio::test(start_paused = true)]
    async fn open_mode_ignores_app_relay_policy_for_enforcement_and_attribution() {
        use crate::auth::middleware::{AppContext, RateLimits};

        let spoofed = uuid::Uuid::new_v4();
        let server = server_with_config(|config| {
            config.app_id_allowlist_enabled = false;
            config.rate_limit_config.max_relay_bytes = 1000;
            config.rate_limit_config.max_room_relay_bytes = 100_000;
            config.rate_limit_config.time_window = Duration::from_secs(60);
        })
        .await;
        let (sender, mut sender_rx) = register_client(&server).await;
        let (peer, mut peer_rx) = register_client(&server).await;
        let spoofed_context = AppContext {
            id: spoofed,
            name: "spoofed-tier".to_string(),
            organization: None,
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: None,
            // A client-chosen context must not be able to raise the budget;
            // the wire path never sets one, and this test pins that even a
            // hand-built one is ignored in open mode.
            max_relay_bytes: Some(u64::MAX),
            require_connect_token: None,
            rate_limits: RateLimits {
                per_minute: 1000,
                per_hour: 60_000,
                per_day: 1_440_000,
            },
        };
        // Both members carry the same spoofed identity: app-scoped room
        // admission (#520) otherwise refuses a cross-app join into an owned
        // room.
        server.set_client_app_context(&sender, spoofed_context.clone());
        server.set_client_app_context(&peer, spoofed_context);
        join_shared_room(
            &server,
            vec![(&sender, &mut sender_rx), (&peer, &mut peer_rx)],
        )
        .await;

        // 1000 admitted under the global budget; a spoofed u64::MAX override
        // would have admitted far more.
        server
            .handle_game_data_binary(
                &sender,
                GameDataEncoding::MessagePack,
                Bytes::from(vec![0u8; 1000]),
            )
            .await;
        server
            .handle_game_data_binary(
                &sender,
                GameDataEncoding::MessagePack,
                Bytes::from(vec![0u8; 1]),
            )
            .await;
        expect_error(
            recv_relaxed(&mut sender_rx).await,
            ErrorCode::RateLimitExceeded,
        );
        match recv_relaxed(&mut peer_rx).await.as_ref() {
            ServerMessage::GameDataBinary { payload, .. } => assert_eq!(payload.len(), 1000),
            other => panic!("expected the first relayed frame, got {other:?}"),
        }

        let snapshot = server.metrics().snapshot().await;
        assert_eq!(snapshot.players.relay_bytes_total, 1000);
        assert!(
            snapshot.players.app_relay_bytes.is_empty(),
            "open-mode relays are never attributed per app: the label is spoofable"
        );
    }

    /// Per-encoding game-data size ceilings (issue #634): a configured
    /// `security.max_game_data_bytes.<encoding>` bounds that encoding's raw
    /// payload bytes at admission — exactly at the cap is relayed, one byte
    /// over is refused with `MESSAGE_TOO_LARGE` — while encodings without a
    /// configured cap keep the `max_message_size` frame cap. The rejected
    /// frame charges no relay budget and relays nothing.
    #[tokio::test(start_paused = true)]
    async fn per_encoding_size_ceilings_bound_the_binary_lane() {
        // Global frame cap far above the per-encoding caps, so every verdict
        // below is attributable to the per-encoding knob alone.
        let server = server_with_config(|config| {
            config.max_message_size = 4096;
            config.max_signal_bytes = 4096;
            config.max_connection_info_bytes = 4096;
            config.max_game_data_bytes = Some(crate::config::GameDataBytesLimits {
                rkyv: Some(16),
                protobuf: Some(16),
                ..Default::default()
            });
        })
        .await;
        let (sender, mut sender_rx) = register_client(&server).await;
        let (peer, mut peer_rx) = register_client(&server).await;
        join_shared_room(
            &server,
            vec![(&sender, &mut sender_rx), (&peer, &mut peer_rx)],
        )
        .await;

        struct Case {
            name: &'static str,
            encoding: GameDataEncoding,
            payload_len: usize,
            expect_relay: bool,
        }

        let cases = [
            // Capped encodings: the knob is the authority at the boundary.
            Case {
                name: "rkyv exactly at cap",
                encoding: GameDataEncoding::Rkyv,
                payload_len: 16,
                expect_relay: true,
            },
            Case {
                name: "rkyv one byte over cap",
                encoding: GameDataEncoding::Rkyv,
                payload_len: 17,
                expect_relay: false,
            },
            Case {
                name: "protobuf exactly at cap",
                encoding: GameDataEncoding::Protobuf,
                payload_len: 16,
                expect_relay: true,
            },
            Case {
                name: "protobuf one byte over cap",
                encoding: GameDataEncoding::Protobuf,
                payload_len: 17,
                expect_relay: false,
            },
            // message_pack has no configured cap: the frame cap (4096) still
            // admits what the capped encodings reject.
            Case {
                name: "uncapped encoding keeps the frame cap",
                encoding: GameDataEncoding::MessagePack,
                payload_len: 17,
                expect_relay: true,
            },
        ];

        for case in cases {
            server
                .handle_game_data_binary(
                    &sender,
                    case.encoding,
                    Bytes::from(vec![0u8; case.payload_len]),
                )
                .await;
            if case.expect_relay {
                match recv(&mut peer_rx).await.as_ref() {
                    ServerMessage::GameDataBinary { payload, .. } => {
                        assert_eq!(
                            payload.len(),
                            case.payload_len,
                            "{}: the frame must relay intact",
                            case.name
                        );
                    }
                    other => panic!("{}: expected relayed game data, got {other:?}", case.name),
                }
            } else {
                expect_error(recv(&mut sender_rx).await, ErrorCode::MessageTooLarge);
                match timeout(Duration::from_millis(100), peer_rx.recv()).await {
                    Err(_) => {}
                    Ok(Some(message)) => {
                        panic!(
                            "{}: oversized frame must not relay, got {message:?}",
                            case.name
                        )
                    }
                    Ok(None) => panic!("{}: peer channel closed unexpectedly", case.name),
                }
            }
        }
    }

    /// The text lane honors a configured `security.max_game_data_bytes.json`
    /// cap on the canonical-JSON measure (the same bytes the relay budgets
    /// charge), and JSON without a configured cap keeps the frame cap
    /// (identity with the pre-#634 behavior).
    #[tokio::test(start_paused = true)]
    async fn per_encoding_size_ceilings_bound_the_text_lane() {
        let server = server_with_config(|config| {
            config.max_game_data_bytes = Some(crate::config::GameDataBytesLimits {
                json: Some(16),
                ..Default::default()
            });
        })
        .await;
        let (sender, mut sender_rx) = register_client(&server).await;
        let (peer, mut peer_rx) = register_client(&server).await;
        join_shared_room(
            &server,
            vec![(&sender, &mut sender_rx), (&peer, &mut peer_rx)],
        )
        .await;

        // Canonical JSON of {"k":"v"} is 9 bytes: under the cap, relayed.
        server
            .handle_game_data(&sender, serde_json::json!({"k": "v"}), None, None)
            .await;
        match recv(&mut peer_rx).await.as_ref() {
            ServerMessage::GameData { data, .. } => {
                assert_eq!(*data, serde_json::json!({"k": "v"}));
            }
            other => panic!("expected relayed JSON game data, got {other:?}"),
        }

        // 20 bytes of canonical JSON: over the 16-byte cap, refused.
        let oversized = serde_json::json!({"key": "value-value"});
        server
            .handle_game_data(&sender, oversized.clone(), None, None)
            .await;
        expect_error(recv(&mut sender_rx).await, ErrorCode::MessageTooLarge);
        match timeout(Duration::from_millis(100), peer_rx.recv()).await {
            Err(_) => {}
            Ok(Some(message)) => panic!("oversized JSON must not relay, got {message:?}"),
            Ok(None) => panic!("peer channel closed while checking for silence"),
        }
    }

    fn json_payload_of_len(len: usize) -> String {
        const PREFIX: &str = "{\"d\":\"";
        const SUFFIX: &str = "\"}";
        let fill = len - PREFIX.len() - SUFFIX.len();
        format!("{PREFIX}{}{SUFFIX}", "x".repeat(fill))
    }

    async fn relay_compact_json(
        server: &Arc<EnhancedGameServer>,
        sender: &PlayerId,
        payload: &str,
    ) {
        use crate::protocol::compact::{encode_compact_client_frame, CompactClientFrame};
        let mut wire = Vec::new();
        encode_compact_client_frame(
            &CompactClientFrame::Broadcast {
                encoding: GameDataEncoding::Json,
                delivery: crate::protocol::compact::CompactDelivery::Reliable,
                codec: None,
                payload: payload.as_bytes(),
            },
            &mut wire,
        )
        .expect("compact frame encodes");
        let lifecycle = server
            .connection_manager
            .client_lifecycle(sender)
            .expect("sender lifecycle");
        server
            .handle_compact_game_data_frame_from_lifecycle(sender, Bytes::from(wire), lifecycle)
            .await;
    }

    /// #2170: a compact JSON frame over the effective JSON cap is refused
    /// with `MESSAGE_TOO_LARGE`, charges no relay budget, and relays nothing.
    /// The effective cap is `security.max_game_data_bytes.json` when set,
    /// otherwise `security.max_message_size`. A payload exactly at the cap
    /// still relays byte for byte.
    #[tokio::test(start_paused = true)]
    async fn compact_json_size_ceiling_bounds_the_text_lane() {
        struct Case {
            name: &'static str,
            max_message_size: usize,
            limits: Option<crate::config::GameDataBytesLimits>,
            cap: usize,
        }

        let cases = [
            Case {
                name: "absent max_game_data_bytes falls back to max_message_size",
                max_message_size: 512,
                limits: None,
                cap: 512,
            },
            Case {
                name: "configured json cap wins",
                max_message_size: 512,
                limits: Some(crate::config::GameDataBytesLimits {
                    json: Some(64),
                    ..Default::default()
                }),
                cap: 64,
            },
            Case {
                name: "missing json key falls back to max_message_size",
                max_message_size: 512,
                limits: Some(crate::config::GameDataBytesLimits {
                    message_pack: Some(32),
                    ..Default::default()
                }),
                cap: 512,
            },
        ];

        for case in cases {
            let server = server_with_config(|config| {
                config.max_message_size = case.max_message_size;
                config.max_signal_bytes = case.max_message_size;
                config.max_connection_info_bytes = case.max_message_size;
                config.max_game_data_bytes = case.limits;
            })
            .await;
            let (sender, mut sender_rx) = register_client(&server).await;
            let (peer, mut peer_rx) = register_client(&server).await;
            let room_id = join_shared_room(
                &server,
                vec![(&sender, &mut sender_rx), (&peer, &mut peer_rx)],
            )
            .await;
            for player in [&sender, &peer] {
                server.set_client_protocol(
                    player,
                    crate::server::NegotiatedProtocol {
                        version: 3,
                        ..crate::server::NegotiatedProtocol::default()
                    },
                );
            }
            server.set_client_compact_game_data(&sender, true);

            let at_cap = json_payload_of_len(case.cap);
            relay_compact_json(&server, &sender, &at_cap).await;
            match recv(&mut peer_rx).await.as_ref() {
                ServerMessage::GameDataRaw { data, .. } => {
                    assert_eq!(
                        data.get(),
                        at_cap.as_str(),
                        "{}: a payload at the cap must relay byte for byte",
                        case.name
                    );
                }
                other => panic!(
                    "{}: expected relayed JSON game data, got {other:?}",
                    case.name
                ),
            }
            assert_silent(&mut peer_rx, "one compact frame must relay once");
            assert_silent(&mut sender_rx, "accepted compact JSON must send no error");
            let snapshot = server.metrics().snapshot().await;
            assert_eq!(
                snapshot.players.relay_bytes_total, case.cap as u64,
                "{}: accepted compact JSON charges its relayed payload bytes",
                case.name
            );

            let oversized = json_payload_of_len(case.cap + 1);
            relay_compact_json(&server, &sender, &oversized).await;
            assert_silent(&mut peer_rx, "oversized compact JSON must not relay");
            expect_error(recv(&mut sender_rx).await, ErrorCode::MessageTooLarge);
            let snapshot = server.metrics().snapshot().await;
            assert_eq!(
                snapshot.players.relay_bytes_total, case.cap as u64,
                "{}: refused compact JSON must charge no relay budget",
                case.name
            );
            // Charge the rest of each window budget: any charge from the
            // refused frame would overflow these windows.
            server
                .rate_limiter
                .check_relay_bytes(
                    &sender,
                    server.config.rate_limit_config.max_relay_bytes - case.cap as u64,
                    None,
                )
                .await
                .expect("refused compact JSON leaves the sender budget intact");
            server
                .rate_limiter
                .check_room_relay_bytes(
                    &room_id,
                    server.config.rate_limit_config.max_room_relay_bytes - case.cap as u64,
                )
                .await
                .expect("refused compact JSON leaves the room budget intact");
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum EffectiveCapRoute {
        Text,
        Binary,
        Compact,
        Codec,
        AddressedCompact,
        AddressedBinary,
    }

    impl EffectiveCapRoute {
        const fn name(self) -> &'static str {
            match self {
                Self::Text => "text",
                Self::Binary => "binary",
                Self::Compact => "compact",
                Self::Codec => "codec",
                Self::AddressedCompact => "addressed-compact",
                Self::AddressedBinary => "addressed-binary",
            }
        }
    }

    async fn send_effective_cap_route(
        server: &Arc<EnhancedGameServer>,
        route: EffectiveCapRoute,
        sender: &PlayerId,
        peer: &PlayerId,
        lifecycle: &Arc<crate::server::ClientLifecycle>,
        peer_index: u32,
        encoding: GameDataEncoding,
        payload: &[u8],
    ) {
        use crate::protocol::compact::{
            encode_compact_client_frame, CompactClientFrame, CompactCodecSection, CompactDelivery,
            GameDataCodec,
        };

        match route {
            EffectiveCapRoute::Text => {
                let value: serde_json::Value =
                    serde_json::from_slice(payload).expect("text payload is JSON");
                server.handle_game_data(sender, value, None, None).await;
            }
            EffectiveCapRoute::Binary => {
                server
                    .handle_game_data_binary(sender, encoding, Bytes::copy_from_slice(payload))
                    .await;
            }
            EffectiveCapRoute::Compact => {
                let mut wire = Vec::new();
                encode_compact_client_frame(
                    &CompactClientFrame::Broadcast {
                        encoding,
                        delivery: CompactDelivery::Reliable,
                        codec: None,
                        payload,
                    },
                    &mut wire,
                )
                .expect("compact frame encodes");
                server
                    .handle_compact_game_data_frame_from_lifecycle(
                        sender,
                        Bytes::from(wire),
                        Arc::clone(lifecycle),
                    )
                    .await;
            }
            EffectiveCapRoute::Codec => {
                let mut wire = Vec::new();
                encode_compact_client_frame(
                    &CompactClientFrame::Broadcast {
                        encoding,
                        delivery: CompactDelivery::Reliable,
                        codec: Some(CompactCodecSection::new(GameDataCodec::Zstd)),
                        payload,
                    },
                    &mut wire,
                )
                .expect("compact codec frame encodes");
                server
                    .handle_compact_game_data_frame_from_lifecycle(
                        sender,
                        Bytes::from(wire),
                        Arc::clone(lifecycle),
                    )
                    .await;
            }
            EffectiveCapRoute::AddressedCompact => {
                let mut wire = Vec::new();
                encode_compact_client_frame(
                    &CompactClientFrame::Addressed {
                        encoding,
                        target_index: peer_index,
                        codec: None,
                        payload,
                    },
                    &mut wire,
                )
                .expect("compact addressed frame encodes");
                server
                    .handle_compact_game_data_frame_from_lifecycle(
                        sender,
                        Bytes::from(wire),
                        Arc::clone(lifecycle),
                    )
                    .await;
            }
            EffectiveCapRoute::AddressedBinary => {
                server
                    .handle_addressed_game_data_binary_from_lifecycle(
                        sender,
                        encoding,
                        Bytes::copy_from_slice(payload),
                        Arc::clone(lifecycle),
                        crate::server::AddressedTarget::Player(*peer),
                    )
                    .await;
            }
        }
    }

    #[test]
    fn effective_game_data_cap_resolver_clamps_and_keeps_configured_source() {
        use crate::config::GameDataBytesLimits;

        let limits = GameDataBytesLimits {
            json: Some(10),
            message_pack: Some(200),
            rkyv: None,
            protobuf: Some(50),
        };
        let frame_cap = 100;
        let cases = [
            (GameDataEncoding::Json, 10, true),
            (GameDataEncoding::MessagePack, frame_cap, true),
            (GameDataEncoding::Rkyv, frame_cap, false),
            (GameDataEncoding::Protobuf, 50, true),
        ];
        for (encoding, expected_max, expected_configured) in cases {
            let resolved = GameDataBytesLimits::effective_cap(Some(&limits), encoding, frame_cap);
            assert_eq!(
                resolved,
                (expected_max, expected_configured),
                "{encoding:?}"
            );
            let absent = GameDataBytesLimits::effective_cap(None, encoding, frame_cap);
            assert_eq!(absent, (frame_cap, false), "{encoding:?} absent");
        }
    }

    /// #2248: one effective-cap resolver drives every game-data route.
    /// Every encoding is checked with a configured per-encoding cap and with
    /// the absent-cap fallback, at exact cap (relay) and cap+1
    /// (`MESSAGE_TOO_LARGE`, no relay). `protocol_types` pins the disclosure
    /// projection; this matrix pins the text, binary, compact, codec, and
    /// both addressed routes.
    #[tokio::test(start_paused = true)]
    async fn effective_game_data_cap_routes_matrix() {
        use crate::config::GameDataBytesLimits;
        use crate::protocol::compact::GameDataCodecSet;

        const FRAME_CAP: usize = 512;
        let configured_limits = GameDataBytesLimits {
            json: Some(64),
            message_pack: Some(48),
            rkyv: Some(80),
            protobuf: Some(96),
        };
        let configs = [("configured", Some(configured_limits)), ("absent", None)];
        let encodings = [
            GameDataEncoding::Json,
            GameDataEncoding::MessagePack,
            GameDataEncoding::Rkyv,
            GameDataEncoding::Protobuf,
        ];

        for (config_name, limits) in configs {
            let server = server_with_config(|config| {
                config.max_message_size = FRAME_CAP;
                config.max_signal_bytes = FRAME_CAP;
                config.max_connection_info_bytes = FRAME_CAP;
                config.max_game_data_bytes = limits.clone();
            })
            .await;
            let (sender, mut sender_rx) = register_client(&server).await;
            let (peer, mut peer_rx) = register_client(&server).await;
            let room_id = join_shared_room(
                &server,
                vec![(&sender, &mut sender_rx), (&peer, &mut peer_rx)],
            )
            .await;
            for player in [&sender, &peer] {
                server.set_client_protocol(
                    player,
                    crate::server::NegotiatedProtocol {
                        version: 3,
                        ..crate::server::NegotiatedProtocol::default()
                    },
                );
                server.set_client_compact_game_data(player, true);
                server.set_client_addressed_binary(player, true);
                server.set_client_game_data_codecs(player, GameDataCodecSet::all());
            }
            let lifecycle = server
                .connection_manager
                .client_lifecycle(&sender)
                .expect("sender lifecycle");
            let peer_index = server
                .connection_manager
                .current_relay_stamp_in_room(&peer, &room_id)
                .expect("seated peer")
                .sender_index;

            for encoding in encodings {
                let cap = limits
                    .as_ref()
                    .and_then(|limits| limits.cap_for(encoding))
                    .unwrap_or(FRAME_CAP);
                for player in [&sender, &peer] {
                    server.set_client_game_data_format(player, encoding);
                }
                let routes: &[EffectiveCapRoute] = if encoding == GameDataEncoding::Json {
                    &[
                        EffectiveCapRoute::Text,
                        EffectiveCapRoute::Binary,
                        EffectiveCapRoute::Compact,
                        EffectiveCapRoute::Codec,
                        EffectiveCapRoute::AddressedCompact,
                        EffectiveCapRoute::AddressedBinary,
                    ]
                } else {
                    &[
                        EffectiveCapRoute::Binary,
                        EffectiveCapRoute::Compact,
                        EffectiveCapRoute::Codec,
                        EffectiveCapRoute::AddressedCompact,
                        EffectiveCapRoute::AddressedBinary,
                    ]
                };

                for &route in routes {
                    let context = format!("{config_name} {encoding:?} {} cap {cap}", route.name());
                    let payload_of_len = |len: usize| {
                        if encoding == GameDataEncoding::Json {
                            json_payload_of_len(len)
                        } else {
                            "x".repeat(len)
                        }
                    };
                    let at_cap = payload_of_len(cap);
                    send_effective_cap_route(
                        &server,
                        route,
                        &sender,
                        &peer,
                        &lifecycle,
                        peer_index,
                        encoding,
                        at_cap.as_bytes(),
                    )
                    .await;
                    match recv(&mut peer_rx).await.as_ref() {
                        ServerMessage::GameData { data, .. } => {
                            let expected: serde_json::Value =
                                serde_json::from_str(&at_cap).expect("expected JSON payload");
                            assert_eq!(*data, expected, "{context}: exact-cap text relay");
                        }
                        ServerMessage::GameDataRaw { data, .. }
                            if encoding == GameDataEncoding::Json
                                && matches!(
                                    route,
                                    EffectiveCapRoute::Compact | EffectiveCapRoute::Codec
                                ) =>
                        {
                            assert_eq!(
                                data.get().as_bytes(),
                                at_cap.as_bytes(),
                                "{context}: exact-cap game data relay"
                            );
                        }
                        ServerMessage::AddressedGameDataBinary {
                            encoding: actual_encoding,
                            payload,
                            ..
                        } => {
                            assert_eq!(*actual_encoding, encoding, "{context}");
                            assert_eq!(
                                payload.as_ref(),
                                at_cap.as_bytes(),
                                "{context}: exact-cap addressed relay"
                            );
                        }
                        ServerMessage::GameDataBinary {
                            encoding: actual_encoding,
                            payload,
                            ..
                        } => {
                            assert_eq!(*actual_encoding, encoding, "{context}");
                            assert_eq!(
                                payload.as_ref(),
                                at_cap.as_bytes(),
                                "{context}: exact-cap binary relay"
                            );
                        }
                        other => panic!("{context}: expected relayed game data, got {other:?}"),
                    }
                    assert_silent(&mut peer_rx, &format!("{context}: one exact relay"));
                    assert_silent(
                        &mut sender_rx,
                        &format!("{context}: accepted send is silent"),
                    );

                    let cap_plus_one = payload_of_len(cap + 1);
                    send_effective_cap_route(
                        &server,
                        route,
                        &sender,
                        &peer,
                        &lifecycle,
                        peer_index,
                        encoding,
                        cap_plus_one.as_bytes(),
                    )
                    .await;
                    expect_error(recv(&mut sender_rx).await, ErrorCode::MessageTooLarge);
                    assert_silent(&mut peer_rx, &format!("{context}: cap+1 must not relay"));
                }
            }
        }
    }
}

mod json_size_tests {
    use super::super::game_data::game_data_json_len;
    use proptest::prelude::*;

    /// Generate bounded nested values for the independent serializer oracle.
    fn json_values() -> impl Strategy<Value = serde_json::Value> {
        prop_oneof![
            Just(serde_json::Value::Null),
            any::<bool>().prop_map(serde_json::Value::Bool),
            any::<i64>().prop_map(|value| serde_json::json!(value)),
            any::<u64>().prop_map(|value| serde_json::json!(value)),
            any::<f64>().prop_map(|value| serde_json::json!(value)),
            any::<String>().prop_map(serde_json::Value::String),
        ]
        .prop_recursive(5, 128, 8, |inner| {
            prop_oneof![
                proptest::collection::vec(inner.clone(), 0..8).prop_map(serde_json::Value::Array),
                proptest::collection::btree_map(any::<String>(), inner, 0..8)
                    .prop_map(|values| serde_json::Value::Object(values.into_iter().collect())),
            ]
        })
    }

    proptest! {
        #[test]
        #[cfg_attr(miri, ignore)]
        /// Compare nested JSON size counts with independent serializer output.
        fn game_data_json_size_matches_canonical_serialization(value in json_values()) {
            prop_assert_eq!(game_data_json_len(&value), serde_json::to_vec(&value).unwrap().len());
        }
    }

    #[test]
    /// Pin escape counts, byte offsets and numeric boundaries against serialization.
    fn game_data_json_size_preserves_escapes_numbers_and_chunk_boundaries() {
        for byte in 0_u8..=127 {
            for offset in 0..8 {
                let mut text = "x".repeat(offset);
                text.push(char::from(byte));
                text.push_str("é雪😀");
                let value = serde_json::json!(text);
                assert_eq!(
                    game_data_json_len(&value),
                    serde_json::to_vec(&value).unwrap().len()
                );
            }
        }
        let controls: String = (0_u8..=127).map(char::from).collect();
        for length in [0, 1, 7, 8, 9, 15, 16, 17, 255, 256, 257] {
            for value in [
                serde_json::json!("x".repeat(length)),
                serde_json::json!({controls.clone(): [controls.repeat(length), "雪😀é"]}),
            ] {
                assert_eq!(
                    game_data_json_len(&value),
                    serde_json::to_vec(&value).unwrap().len()
                );
            }
        }
        for value in [0_u64, 1, 9, 10, 99, 100, u64::MAX] {
            let value = serde_json::json!(value);
            assert_eq!(
                game_data_json_len(&value),
                serde_json::to_vec(&value).unwrap().len()
            );
        }
        for value in [i64::MIN, -100, -10, -1, 0, i64::MAX] {
            let value = serde_json::json!(value);
            assert_eq!(
                game_data_json_len(&value),
                serde_json::to_vec(&value).unwrap().len()
            );
        }
        for value in [-0.0, f64::MIN, f64::MAX, f64::MIN_POSITIVE, 1e-200, 1e200] {
            let value = serde_json::json!(value);
            assert_eq!(
                game_data_json_len(&value),
                serde_json::to_vec(&value).unwrap().len()
            );
        }
    }
}
