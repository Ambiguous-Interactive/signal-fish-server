use super::game_data::broadcast_game_data_with;
use super::{
    ConditionalDeliveryReservation, ConnectionManager, InMemoryMessageCoordinator, RoutingGate,
    RoutingGateRegistry,
};
use crate::coordination::{
    ClientDeliveryHandle, CloseReason, ConnectionCloseSignal, DeliveryOutcome, DeliverySender,
    ImmediateGameDataBroadcast, MessageCoordinator, RoomMessageTransactionOutcome,
    RoomRecipientMessages,
};
use crate::metrics::ServerMetrics;
use crate::protocol::{
    DeliveryClass, GameDataEncoding, LobbyState, PlayerId, RoomId, ServerMessage,
    SpectatorJoinedPayload,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use tokio::sync::{mpsc, watch, Notify};
use tokio::time::Duration;

#[derive(Clone, Copy, Debug)]
enum ControlCapacityWait {
    InitialTransition,
    ConditionalDelivery,
    ConditionalReservation,
    ConditionalReservationWithoutDrain,
}

#[derive(Clone, Copy, Debug)]
enum ControlQueueKind {
    Legacy,
    Classified,
}

#[derive(Clone, Copy, Debug)]
enum DeadlineBoundary {
    Exact,
    Post,
}

impl DeadlineBoundary {
    fn elapsed(self) -> Duration {
        match self {
            Self::Exact => Duration::from_secs(1),
            Self::Post => Duration::from_millis(1_001),
        }
    }
}

enum ControlReceiver {
    Legacy(mpsc::Receiver<Arc<ServerMessage>>),
    Classified(crate::coordination::outbound_queue::OutboundReceiver),
}

impl ControlReceiver {
    fn close(&mut self) {
        match self {
            Self::Legacy(receiver) => receiver.close(),
            Self::Classified(receiver) => receiver.close(),
        }
    }

    fn pop_message(&mut self, context: &str) -> Arc<ServerMessage> {
        match self {
            Self::Legacy(receiver) => receiver.try_recv().expect(context),
            Self::Classified(receiver) => {
                let queued = receiver.try_recv().expect(context);
                match queued.payload {
                    crate::coordination::outbound_queue::OutboundPayload::Message(message) => {
                        message
                    }
                    payload => panic!("{context}: expected control message, got {payload:?}"),
                }
            }
        }
    }

    fn assert_empty(&mut self, context: &str) {
        match self {
            Self::Legacy(receiver) => assert!(
                matches!(receiver.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
                "{context}: legacy queue must remain open and empty"
            ),
            Self::Classified(receiver) => assert!(
                matches!(
                    receiver.try_recv(),
                    Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
                ),
                "{context}: classified queue must remain open and empty"
            ),
        }
    }

    fn assert_disconnected(&mut self, context: &str) {
        match self {
            Self::Legacy(receiver) => assert!(
                matches!(
                    receiver.try_recv(),
                    Err(mpsc::error::TryRecvError::Disconnected)
                ),
                "{context}: legacy queue must be disconnected"
            ),
            Self::Classified(receiver) => assert!(
                matches!(
                    receiver.try_recv(),
                    Err(crate::coordination::outbound_queue::TryReceiveError::Disconnected)
                ),
                "{context}: classified queue must be disconnected"
            ),
        }
    }
}

fn full_control_queue(
    kind: ControlQueueKind,
) -> (
    ClientDeliveryHandle,
    crate::coordination::ConnectionCloseListener,
    ControlReceiver,
) {
    let (close, close_listener) = ConnectionCloseSignal::channel();
    match kind {
        ControlQueueKind::Legacy => {
            let (sender, receiver) = mpsc::channel(1);
            sender
                .try_send(Arc::new(ServerMessage::Pong))
                .expect("prefill must occupy the legacy control queue");
            (
                ClientDeliveryHandle::new(sender, close),
                close_listener,
                ControlReceiver::Legacy(receiver),
            )
        }
        ControlQueueKind::Classified => {
            let (sender, receiver) = crate::coordination::outbound_queue::channel(1, 1);
            sender.set_protocol_version(3);
            sender
                .try_enqueue_control_scoped(Arc::new(ServerMessage::Pong), None, 0)
                .expect("prefill must occupy the classified control lane");
            (
                ClientDeliveryHandle::classified(sender, close),
                close_listener,
                ControlReceiver::Classified(receiver),
            )
        }
    }
}

/// The already-admitted relay transaction owns its tail and physical-route cleanup.
#[tokio::test(start_paused = true)]
async fn unobserved_relay_completions_deliver_or_prune_only_the_original_queue() {
    for immediate in [false, true] {
        for outcome in ["drain", "timeout", "replacement"] {
            let metrics = Arc::new(ServerMetrics::new());
            let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
                Duration::from_secs(1),
                Arc::clone(&metrics),
            );
            let room = RoomId::new_v4();
            let source = PlayerId::new_v4();
            let recipient = PlayerId::new_v4();
            let (handle, close, mut receiver) = full_control_queue(ControlQueueKind::Legacy);
            coordinator
                .register_local_client(recipient, Some(room), handle)
                .await
                .unwrap();
            let expected = ServerMessage::GameData {
                from_player: source,
                data: serde_json::json!({"tail": "exact"}),
                seq: Some(1),
                epoch: Some(1),
                class: None,
                key: None,
                sender_index: None,
            };
            let expected_value = serde_json::to_value(&expected).unwrap();
            let mut message = Some(expected);
            let mut build = || message.take();
            if immediate {
                match coordinator.try_broadcast_to_room_except_with_borrowed_owned_message(
                    &room, &source, &mut build,
                ) {
                    ImmediateGameDataBroadcast::Pending(completion) => drop(completion),
                    _ => panic!("a full recipient must return its owned pending observation"),
                }
            } else {
                match coordinator
                    .enqueue_relay_broadcast_after_contention(&room, &source, &mut build)
                    .await
                {
                    crate::coordination::RelayEnqueueOutcome::AwaitFinish(completion) => {
                        drop(completion)
                    }
                    _ => panic!("a full recipient must return its owned contention observation"),
                }
            }
            assert!(message.is_none());
            assert_eq!(
                metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
                1
            );
            assert_eq!(
                metrics.websocket_messages_dropped.load(Ordering::Relaxed),
                0
            );
            let replacement_receiver = if outcome == "replacement" {
                let (sender, receiver) = mpsc::channel(2);
                coordinator
                    .register_local_client(
                        recipient,
                        Some(room),
                        ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
                    )
                    .await
                    .unwrap();
                Some(receiver)
            } else {
                None
            };
            if outcome == "drain" {
                assert!(matches!(
                    receiver.pop_message("drain the full queue").as_ref(),
                    ServerMessage::Pong
                ));
                let ControlReceiver::Legacy(receiver) = &mut receiver else {
                    unreachable!()
                };
                let tail = tokio::time::timeout(Duration::from_millis(500), receiver.recv())
                    .await
                    .expect("unpolled observation must not cancel the admitted tail")
                    .unwrap();
                assert_eq!(serde_json::to_value(tail.as_ref()).unwrap(), expected_value);
            } else {
                tokio::time::advance(Duration::from_millis(1_001)).await;
            }
            let finished = tokio::time::timeout(
                Duration::from_secs(1),
                coordinator.relay_order_gates.write(source),
            )
            .await
            .expect("owned cleanup must finish without its observer");
            drop(finished);
            let clients = coordinator.local_clients.read().await;
            match outcome {
                "drain" => {
                    assert!(clients.contains_key(&recipient));
                    assert_eq!(close.requested_reason(), None);
                    assert_eq!(
                        metrics
                            .websocket_deliveries_enqueued
                            .load(Ordering::Relaxed),
                        1
                    );
                }
                "timeout" => {
                    assert!(!clients.contains_key(&recipient));
                    assert_eq!(close.requested_reason(), Some(CloseReason::SlowConsumer));
                    assert_eq!(
                        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
                        1
                    );
                }
                "replacement" => {
                    assert!(clients.contains_key(&recipient));
                    assert_eq!(close.requested_reason(), Some(CloseReason::SlowConsumer));
                    assert_eq!(replacement_receiver.as_ref().unwrap().len(), 0);
                    assert_eq!(clients[&recipient].close.requested_reason(), None);
                }
                _ => unreachable!(),
            }
        }
    }
}

// Regression #858: a reservation cannot hide known receiver loss at submission.
#[tokio::test]
async fn reserved_control_detects_receiver_loss_before_send() {
    for kind in [ControlQueueKind::Legacy, ControlQueueKind::Classified] {
        for wait_for_reservation in [false, true] {
            for drop_receiver in [false, true] {
                let context =
                    format!("{kind:?}, wait={wait_for_reservation}, drop={drop_receiver}");
                let (delivery, _listener, mut receiver) = full_control_queue(kind);
                receiver.pop_message("drain the initial control");
                let permit = if wait_for_reservation {
                    delivery.sender.reserve_control(None).await
                } else {
                    delivery.sender.try_reserve_control(None)
                }
                .expect("reserve while receiver is live");
                let mut receiver = Some(receiver);
                if drop_receiver {
                    drop(receiver.take());
                } else {
                    receiver.as_mut().expect("retained receiver").close();
                }
                assert!(
                    permit.send(Arc::new(ServerMessage::Pong)).is_err(),
                    "{context}: reject a known closed receiver"
                );
                if let Some(mut receiver) = receiver {
                    receiver.assert_disconnected(&context);
                }
            }
            let (delivery, _listener, mut receiver) = full_control_queue(kind);
            receiver.pop_message("drain the positive control");
            let permit = if wait_for_reservation {
                delivery.sender.reserve_control(None).await
            } else {
                delivery.sender.try_reserve_control(None)
            }
            .expect("reserve positive control");
            assert!(
                permit
                    .send(Arc::new(ServerMessage::Pong))
                    .expect("live send")
                    .enqueued
            );
            assert!(matches!(
                receiver.pop_message("live receipt").as_ref(),
                ServerMessage::Pong
            ));
            receiver.assert_empty("live receiver has exactly one receipt");
        }
    }
}

fn start_control_capacity_wait(
    case: ControlCapacityWait,
    coordinator: Arc<InMemoryMessageCoordinator>,
    player_id: PlayerId,
    handle: ClientDeliveryHandle,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = DeliveryOutcome> + Send>> {
    match case {
        ControlCapacityWait::InitialTransition => Box::pin(async move {
            match coordinator
                .reserve_initial_transition(player_id, &handle, None)
                .await
            {
                Ok(_permit) => DeliveryOutcome::Delivered,
                Err(outcome) => outcome,
            }
        }),
        ControlCapacityWait::ConditionalDelivery => {
            let (drain_tx, drain) = watch::channel(false);
            Box::pin(async move {
                let _drain_tx = drain_tx;
                coordinator
                    .deliver_to_one_if(
                        player_id,
                        handle,
                        Arc::new(ServerMessage::Pong),
                        &|| true,
                        drain,
                    )
                    .await
                    .unwrap_or(DeliveryOutcome::Canceled)
            })
        }
        ControlCapacityWait::ConditionalReservation
        | ControlCapacityWait::ConditionalReservationWithoutDrain => {
            let (drain_tx, drain) = watch::channel(false);
            Box::pin(async move {
                let _drain_tx = drain_tx;
                let reservation = if matches!(case, ControlCapacityWait::ConditionalReservation) {
                    coordinator
                        .reserve_one_if(player_id, handle, &|| true, drain, None, None)
                        .await
                } else {
                    coordinator
                        .reserve_one_if(player_id, handle, &|| true, None, None, None)
                        .await
                };
                match reservation {
                    ConditionalDeliveryReservation::SlowConsumer { .. } => {
                        DeliveryOutcome::SlowConsumer
                    }
                    ConditionalDeliveryReservation::ChannelClosed { .. } => {
                        DeliveryOutcome::ChannelClosed
                    }
                    ConditionalDeliveryReservation::Canceled => DeliveryOutcome::Canceled,
                    ConditionalDeliveryReservation::Reserved { .. } => DeliveryOutcome::Delivered,
                }
            })
        }
    }
}

async fn wait_for_counter(context: &str, max_yields: usize, mut condition: impl FnMut() -> bool) {
    for _ in 0..max_yields {
        if condition() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("{context}: counter condition never held");
}

#[tokio::test(start_paused = true)]
async fn room_send_cancels_when_sender_changes_during_capacity_wait() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    );
    let room_id = RoomId::new_v4();
    let recipient = PlayerId::new_v4();
    let (handle, close_listener, mut receiver) = full_control_queue(ControlQueueKind::Legacy);
    coordinator
        .register_local_client(recipient, Some(room_id), handle)
        .await
        .expect("route recipient");

    let sender_is_current = AtomicBool::new(true);
    let predicate = || sender_is_current.load(Ordering::SeqCst);
    let mut send = Box::pin(coordinator.send_to_player_in_room_if(
        &recipient,
        &room_id,
        Arc::new(ServerMessage::Pong),
        &predicate,
    ));
    assert!(futures_util::poll!(send.as_mut()).is_pending());
    sender_is_current.store(false, Ordering::SeqCst);
    assert!(matches!(
        receiver.pop_message("free recipient capacity").as_ref(),
        ServerMessage::Pong
    ));
    assert!(!send.await.expect("conditional room send"));
    receiver.assert_empty("stale sender status");
    assert!(
        close_listener.requested_reason().is_none(),
        "recipient stays connected"
    );
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test]
async fn room_transport_report_commit_checks_close_after_the_delivery_predicate() {
    let coordinator = InMemoryMessageCoordinator::new();
    let room_id = RoomId::new_v4();
    let reporter = PlayerId::new_v4();
    let recipient = PlayerId::new_v4();
    let reporter_close = ConnectionCloseSignal::detached();
    let (reporter_tx, _reporter_rx) = mpsc::channel(1);
    let (recipient_tx, mut recipient_rx) = mpsc::channel(1);
    for (player, sender, close) in [
        (reporter, reporter_tx, reporter_close.clone()),
        (recipient, recipient_tx, ConnectionCloseSignal::detached()),
    ] {
        coordinator
            .register_local_client(
                player,
                Some(room_id),
                ClientDeliveryHandle::new(sender, close),
            )
            .await
            .expect("player route");
    }
    let message = Arc::new(ServerMessage::PeerTransportStatus {
        peer_id: reporter,
        transport: crate::protocol::Transport::WebRtc,
        connected: false,
    });

    let checks = AtomicUsize::new(0);
    let eligible = || {
        if checks.fetch_add(1, Ordering::Relaxed) == 1 {
            // Queue capacity is reserved. Model a close request immediately
            // after the caller has decided the report can still be sent.
            assert!(reporter_close.request_close(CloseReason::SlowConsumer));
        }
        true
    };
    let delivered = coordinator
        .send_to_player_in_room_from_if(&recipient, &room_id, &reporter, message, &eligible)
        .await
        .expect("conditional transport report");

    assert_eq!(checks.load(Ordering::Relaxed), 2);
    assert!(!delivered, "the close request won before queue commit");
    let outcome = recipient_rx.try_recv();
    assert!(matches!(outcome, Err(mpsc::error::TryRecvError::Empty)));
}

/// #826: a replacement route cannot lend its live close signal to an older send.
#[tokio::test]
async fn conditional_room_send_rejects_a_replaced_source_socket() {
    let coordinator = InMemoryMessageCoordinator::new();
    let room = RoomId::new_v4();
    let source = PlayerId::new_v4();
    let recipient = PlayerId::new_v4();
    let source_close = ConnectionCloseSignal::detached();
    let (source_tx, _source_rx) = mpsc::channel(1);
    let (recipient_tx, mut recipient_rx) = mpsc::channel(1);
    recipient_tx
        .try_send(Arc::new(ServerMessage::Pong))
        .unwrap();
    for (player, sender, close) in [
        (source, source_tx, source_close.clone()),
        (recipient, recipient_tx, ConnectionCloseSignal::detached()),
    ] {
        coordinator
            .register_local_client(player, Some(room), ClientDeliveryHandle::new(sender, close))
            .await
            .unwrap();
    }
    let message = Arc::new(ServerMessage::Pong);
    let mut delivery = coordinator.send_to_player_in_room_from_socket_if(
        &recipient,
        &room,
        &source,
        &source_close,
        Arc::clone(&message),
        &|| true,
    );
    assert!(futures_util::poll!(&mut delivery).is_pending());

    let replacement_close = ConnectionCloseSignal::detached();
    let (replacement_tx, _replacement_rx) = mpsc::channel(1);
    coordinator
        .register_local_client(
            source,
            Some(room),
            ClientDeliveryHandle::new(replacement_tx, replacement_close.clone()),
        )
        .await
        .unwrap();
    assert!(source_close.requested_reason().is_none());
    let freed_slot = recipient_rx.try_recv().unwrap();
    assert!(matches!(freed_slot.as_ref(), ServerMessage::Pong));
    assert!(
        !delivery.await.unwrap(),
        "cancel at the fresh routing snapshot"
    );
    assert!(
        !coordinator
            .send_to_player_in_room_from_socket_if(
                &recipient,
                &room,
                &source,
                &source_close,
                Arc::clone(&message),
                &|| true,
            )
            .await
            .unwrap(),
        "reject a stale source at initial routing"
    );
    let stale = recipient_rx.try_recv();
    assert!(matches!(stale, Err(mpsc::error::TryRecvError::Empty)));
    assert!(coordinator
        .send_to_player_in_room_from_socket_if(
            &recipient,
            &room,
            &source,
            &replacement_close,
            message,
            &|| true,
        )
        .await
        .unwrap());
    let delivered = recipient_rx.try_recv().unwrap();
    assert!(matches!(delivered.as_ref(), ServerMessage::Pong));
}

#[cfg(feature = "trace-validation")]
#[tokio::test]
async fn conditional_room_send_keeps_successful_trace_correlation() {
    let coordinator = InMemoryMessageCoordinator::new();
    let room_id = RoomId::new_v4();
    let recipient = PlayerId::new_v4();
    let trace = Arc::new(
        crate::trace_validation::DeliveryTraceRecorder::new("conditional-room-send", 2)
            .expect("trace recorder"),
    );
    let (close, _listener) = ConnectionCloseSignal::channel_with_trace(Arc::clone(&trace));
    let trace_close = close.clone();
    let (sender, mut receiver) = mpsc::channel(2);
    coordinator
        .register_local_client(
            recipient,
            Some(room_id),
            ClientDeliveryHandle::new(sender, close),
        )
        .await
        .expect("route recipient");
    assert!(coordinator
        .send_to_player_in_room_if(&recipient, &room_id, Arc::new(ServerMessage::Pong), &|| {
            true
        })
        .await
        .expect("conditional send"));
    let received = receiver.try_recv().expect("queued control message");
    let write_id = trace_close
        .start_trace_write(received.as_ref(), false)
        .expect("writer retains the send's trace ID");
    trace_close.finish_trace_write(write_id, false);
    let mut trace_jsonl = Vec::new();
    trace
        .write_jsonl_to(&mut trace_jsonl)
        .expect("serialize trace");
    let trace_jsonl = String::from_utf8(trace_jsonl).expect("UTF-8 trace");
    assert!(trace_jsonl.contains("\"action\":\"SendFast\""));
    assert!(trace_jsonl.contains("\"action\":\"WriterStart\""));
    assert!(!trace_jsonl.contains("\"action\":\"Unsupported\""));
    assert!(matches!(received.as_ref(), ServerMessage::Pong));
}

#[tokio::test(start_paused = true)]
async fn expired_control_capacity_waits_cannot_revive_after_capacity_returns() {
    let cases = [
        ControlCapacityWait::InitialTransition,
        ControlCapacityWait::ConditionalDelivery,
        ControlCapacityWait::ConditionalReservation,
        ControlCapacityWait::ConditionalReservationWithoutDrain,
    ];
    let queue_kinds = [ControlQueueKind::Legacy, ControlQueueKind::Classified];
    let boundaries = [DeadlineBoundary::Exact, DeadlineBoundary::Post];

    for (case_index, case) in cases.into_iter().enumerate() {
        for (kind_index, kind) in queue_kinds.into_iter().enumerate() {
            for (boundary_index, boundary) in boundaries.into_iter().enumerate() {
                let metrics = Arc::new(ServerMetrics::new());
                let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
                    Duration::from_secs(1),
                    Arc::clone(&metrics),
                ));
                let player_id = PlayerId::from_u128(
                    0x660B_70BA_DA11_4CE1_8168_DA1A_D311_1000
                        + (case_index * 100 + kind_index * 10 + boundary_index) as u128,
                );
                let (handle, close_listener, mut receiver) = full_control_queue(kind);
                let mut wait = start_control_capacity_wait(
                    case,
                    Arc::clone(&coordinator),
                    player_id,
                    handle.clone(),
                );

                assert!(
                    futures_util::poll!(wait.as_mut()).is_pending(),
                    "{case:?}/{kind:?}/{boundary:?} must wait while the control queue is full"
                );
                tokio::time::advance(boundary.elapsed()).await;
                let prefill = receiver.pop_message("capacity must return at the test boundary");
                assert!(matches!(prefill.as_ref(), ServerMessage::Pong));

                assert_eq!(
                    wait.await,
                    DeliveryOutcome::SlowConsumer,
                    "{case:?}/{kind:?}/{boundary:?} must not use capacity returned at or after its deadline"
                );
                receiver.assert_empty(&format!("{case:?}/{kind:?}/{boundary:?}"));
                assert_eq!(
                    close_listener.requested_reason(),
                    Some(CloseReason::SlowConsumer),
                    "{case:?}/{kind:?}/{boundary:?} must expose the slow-consumer close reason"
                );
                assert_eq!(
                    metrics
                        .websocket_slow_consumer_disconnects
                        .load(Ordering::Relaxed),
                    1,
                    "{case:?}/{kind:?}/{boundary:?} must request exactly one slow-consumer close"
                );
                assert_eq!(
                    metrics.websocket_messages_dropped.load(Ordering::Relaxed),
                    1,
                    "{case:?}/{kind:?}/{boundary:?} must account for exactly one expired delivery"
                );
                assert_eq!(
                    metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
                    1,
                    "{case:?}/{kind:?}/{boundary:?} must account for one logical delivery attempt"
                );
                assert_eq!(
                    metrics
                        .websocket_backpressure_events
                        .load(Ordering::Relaxed),
                    1,
                    "{case:?}/{kind:?}/{boundary:?} must account for one full-queue wait"
                );
                assert_eq!(
                    metrics
                        .websocket_deliveries_enqueued
                        .load(Ordering::Relaxed),
                    0,
                    "{case:?}/{kind:?}/{boundary:?} must not account an expired delivery as enqueued"
                );
            }
        }
    }
}

/// Issue #417 (window 1): cancelling a parked conditional wait mid-await —
/// the one exit no select arm controls — must still resolve the attempt as an
/// accounted drop, and must never request a close of the healthy recipient.
#[tokio::test(start_paused = true)]
async fn cancelling_a_parked_conditional_wait_resolves_attempt_accounting() {
    let cases = [
        ControlCapacityWait::InitialTransition,
        ControlCapacityWait::ConditionalDelivery,
        ControlCapacityWait::ConditionalReservation,
        ControlCapacityWait::ConditionalReservationWithoutDrain,
    ];
    let queue_kinds = [ControlQueueKind::Legacy, ControlQueueKind::Classified];

    for (case_index, case) in cases.into_iter().enumerate() {
        for (kind_index, kind) in queue_kinds.into_iter().enumerate() {
            let metrics = Arc::new(ServerMetrics::new());
            let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
                Duration::from_secs(1),
                Arc::clone(&metrics),
            ));
            let player_id = PlayerId::from_u128(
                0x4170_0A51_BEEF_0000_0000_0000_0000_0000 + (case_index * 10 + kind_index) as u128,
            );
            let (handle, close_listener, _receiver) = full_control_queue(kind);
            let mut wait =
                start_control_capacity_wait(case, Arc::clone(&coordinator), player_id, handle);

            assert!(
                futures_util::poll!(wait.as_mut()).is_pending(),
                "{case:?}/{kind:?} must park while the control queue is full"
            );
            // Emulate cancellation of the awaiting caller mid-await.
            drop(wait);

            assert_eq!(
                close_listener.requested_reason(),
                None,
                "{case:?}/{kind:?} a cancelled wait is not a slow-consumer fault of the recipient"
            );
            assert_eq!(
                metrics.websocket_messages_dropped.load(Ordering::Relaxed),
                1,
                "{case:?}/{kind:?} the cancelled attempt must resolve as an accounted drop"
            );
            // The attempt counter is resolved exactly once: one attempt, one
            // drop, nothing enqueued or canceled.
            assert_eq!(
                metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
                1,
                "{case:?}/{kind:?} must have counted exactly one attempt"
            );
            assert_eq!(
                metrics
                    .websocket_deliveries_enqueued
                    .load(Ordering::Relaxed),
                0,
                "{case:?}/{kind:?} must not account a cancelled delivery as enqueued"
            );
            assert_eq!(
                metrics
                    .websocket_deliveries_canceled
                    .load(Ordering::Relaxed),
                0,
                "{case:?}/{kind:?} must not account a cancelled future as a logical cancel"
            );
            assert_eq!(
                metrics
                    .websocket_slow_consumer_disconnects
                    .load(Ordering::Relaxed),
                0,
                "{case:?}/{kind:?} must not disconnect the recipient"
            );
        }
    }
}

/// Regression for #290's deadline-arbitration class across every classified
/// control-capacity wait: a writer release strictly before expiry remains
/// valid even if the producer is not scheduled again until after expiry.
#[tokio::test(start_paused = true)]
async fn predeadline_control_capacity_release_survives_delayed_producer_poll() {
    let cases = [
        ControlCapacityWait::InitialTransition,
        ControlCapacityWait::ConditionalDelivery,
        ControlCapacityWait::ConditionalReservation,
        ControlCapacityWait::ConditionalReservationWithoutDrain,
    ];

    for (index, case) in cases.into_iter().enumerate() {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(1),
            Arc::clone(&metrics),
        ));
        let player_id =
            PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_1800 + index as u128);
        let (handle, close_listener, mut receiver) =
            full_control_queue(ControlQueueKind::Classified);
        let mut wait = start_control_capacity_wait(case, coordinator, player_id, handle);

        assert!(
            futures_util::poll!(wait.as_mut()).is_pending(),
            "{case:?} must register its classified full-queue wait"
        );
        tokio::time::advance(Duration::from_millis(500)).await;
        let prefill = receiver.pop_message("release classified capacity before the deadline");
        assert!(matches!(prefill.as_ref(), ServerMessage::Pong));

        tokio::time::advance(Duration::from_millis(501)).await;
        assert_eq!(
            wait.await,
            DeliveryOutcome::Delivered,
            "{case:?} must retain capacity released before its deadline"
        );
        assert_eq!(
            close_listener.requested_reason(),
            None,
            "{case:?} must not request a slow-consumer close after timely progress"
        );
        assert_eq!(
            metrics
                .websocket_slow_consumer_disconnects
                .load(Ordering::Relaxed),
            0,
            "{case:?} must not count a timely writer as a slow consumer"
        );
        assert_eq!(
            metrics.websocket_messages_dropped.load(Ordering::Relaxed),
            0,
            "{case:?} must not abandon a delivery after timely progress"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn predeadline_permit_release_survives_delayed_producer_poll() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let player_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_1900);
    let (sender, _receiver) = crate::coordination::outbound_queue::channel(1, 1);
    sender.set_protocol_version(3);
    let held_permit = sender
        .try_reserve_control_scoped(0, None)
        .expect("occupy the only classified control slot with a permit");
    let (close, close_listener) = ConnectionCloseSignal::channel();
    let handle = ClientDeliveryHandle::classified(sender, close);
    let mut wait = start_control_capacity_wait(
        ControlCapacityWait::InitialTransition,
        coordinator,
        player_id,
        handle,
    );

    assert!(
        futures_util::poll!(wait.as_mut()).is_pending(),
        "initial transition must wait behind the held permit"
    );
    tokio::time::advance(Duration::from_millis(500)).await;
    drop(held_permit);
    tokio::time::advance(Duration::from_millis(501)).await;

    assert_eq!(wait.await, DeliveryOutcome::Delivered);
    assert_eq!(close_listener.requested_reason(), None);
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0
    );
}

/// Deadline evidence and the reservation must be one atomic queue-state
/// operation. Otherwise a pre-deadline drain followed by a refill can leave a
/// stale boolean that incorrectly admits capacity released only after expiry.
#[tokio::test(start_paused = true)]
async fn refilled_control_capacity_released_after_deadline_cannot_be_claimed() {
    let cases = [
        ControlCapacityWait::InitialTransition,
        ControlCapacityWait::ConditionalDelivery,
        ControlCapacityWait::ConditionalReservation,
        ControlCapacityWait::ConditionalReservationWithoutDrain,
    ];

    for (index, case) in cases.into_iter().enumerate() {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(1),
            Arc::clone(&metrics),
        ));
        let player_id =
            PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_1A00 + index as u128);
        let (handle, close_listener, mut receiver) =
            full_control_queue(ControlQueueKind::Classified);
        let mut wait = start_control_capacity_wait(case, coordinator, player_id, handle.clone());
        assert!(futures_util::poll!(wait.as_mut()).is_pending());

        tokio::time::advance(Duration::from_millis(500)).await;
        drop(receiver.pop_message("briefly return control capacity before the deadline"));
        handle
            .sender
            .try_send(Arc::new(ServerMessage::Pong), None)
            .expect("another producer refills the control lane");
        tokio::time::advance(Duration::from_millis(501)).await;
        drop(receiver.pop_message("refilled control capacity returns after the deadline"));

        assert_eq!(wait.await, DeliveryOutcome::SlowConsumer);
        assert_eq!(
            close_listener.requested_reason(),
            Some(CloseReason::SlowConsumer)
        );
        assert_eq!(
            metrics
                .websocket_slow_consumer_disconnects
                .load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            metrics.websocket_messages_dropped.load(Ordering::Relaxed),
            1
        );
    }
}

#[tokio::test(start_paused = true)]
async fn queue_closure_at_or_after_the_deadline_precedes_slow_consumer_expiry() {
    let cases = [
        ControlCapacityWait::InitialTransition,
        ControlCapacityWait::ConditionalDelivery,
        ControlCapacityWait::ConditionalReservation,
        ControlCapacityWait::ConditionalReservationWithoutDrain,
    ];
    let queue_kinds = [ControlQueueKind::Legacy, ControlQueueKind::Classified];
    let boundaries = [DeadlineBoundary::Exact, DeadlineBoundary::Post];

    for case in cases {
        for kind in queue_kinds {
            for boundary in boundaries {
                let metrics = Arc::new(ServerMetrics::new());
                let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
                    Duration::from_secs(1),
                    Arc::clone(&metrics),
                ));
                let player_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_2000);
                let (handle, close_listener, mut receiver) = full_control_queue(kind);
                let mut wait = start_control_capacity_wait(case, coordinator, player_id, handle);

                assert!(
                    futures_util::poll!(wait.as_mut()).is_pending(),
                    "{case:?}/{kind:?}/{boundary:?} must enter backpressure"
                );
                tokio::time::advance(boundary.elapsed()).await;
                receiver.close();

                assert_eq!(
                    wait.await,
                    DeliveryOutcome::ChannelClosed,
                    "{case:?}/{kind:?}/{boundary:?} must preserve closure at or after the deadline"
                );
                assert_eq!(
                    close_listener.requested_reason(),
                    None,
                    "{case:?}/{kind:?}/{boundary:?} must not misclassify closure as slow consumption"
                );
                assert_eq!(
                    metrics
                        .websocket_deliveries_channel_closed
                        .load(Ordering::Relaxed),
                    1
                );
                assert_eq!(
                    metrics
                        .websocket_slow_consumer_disconnects
                        .load(Ordering::Relaxed),
                    0
                );
                assert_eq!(
                    metrics.websocket_messages_dropped.load(Ordering::Relaxed),
                    0
                );
                let prefill = receiver.pop_message("closed queue retains its existing item");
                assert!(matches!(prefill.as_ref(), ServerMessage::Pong));
                receiver.assert_disconnected(&format!("{case:?}/{kind:?}/{boundary:?}"));
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn classified_generation_cancellation_at_the_deadline_precedes_slow_consumer_expiry() {
    let cases = [
        ControlCapacityWait::InitialTransition,
        ControlCapacityWait::ConditionalDelivery,
        ControlCapacityWait::ConditionalReservation,
        ControlCapacityWait::ConditionalReservationWithoutDrain,
    ];

    for (index, case) in cases.into_iter().enumerate() {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(1),
            Arc::clone(&metrics),
        ));
        let player_id =
            PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_3000 + index as u128);
        let (handle, close_listener, mut receiver) =
            full_control_queue(ControlQueueKind::Classified);
        let mut wait =
            start_control_capacity_wait(case, Arc::clone(&coordinator), player_id, handle.clone());

        assert!(
            futures_util::poll!(wait.as_mut()).is_pending(),
            "{case:?} must enter classified backpressure"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        let prefill = receiver.pop_message("release the classified control lane");
        assert!(matches!(prefill.as_ref(), ServerMessage::Pong));

        // Generation zero may legitimately reserve generation one's
        // transition. Move initial-transition waits two generations ahead so
        // every case is unambiguously stale at the exact deadline.
        let generation_advances = if matches!(case, ControlCapacityWait::InitialTransition) {
            2
        } else {
            1
        };
        let mut current_sender = handle.sender.clone();
        for advance in 0..generation_advances {
            current_sender = current_sender.next_generation();
            current_sender
                .try_send(Arc::new(ServerMessage::RoomLeft), None)
                .expect("advance classified queue generation at the deadline");
            if advance + 1 < generation_advances {
                let transition =
                    receiver.pop_message("release capacity for the next generation transition");
                assert!(matches!(transition.as_ref(), ServerMessage::RoomLeft));
            }
        }

        assert_eq!(
            wait.await,
            DeliveryOutcome::Canceled,
            "{case:?} must preserve the classified generation fence at the deadline"
        );
        assert_eq!(
            close_listener.requested_reason(),
            None,
            "{case:?} must not close a stale classified generation as a slow consumer"
        );
        assert_eq!(
            metrics
                .websocket_deliveries_canceled
                .load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            metrics
                .websocket_slow_consumer_disconnects
                .load(Ordering::Relaxed),
            0
        );
        assert_eq!(
            metrics.websocket_messages_dropped.load(Ordering::Relaxed),
            0
        );
        assert_eq!(
            metrics
                .websocket_deliveries_enqueued
                .load(Ordering::Relaxed),
            0,
            "{case:?} must not account any late coordinator enqueue"
        );
        let transition = receiver.pop_message("only the explicit generation transition remains");
        assert!(matches!(transition.as_ref(), ServerMessage::RoomLeft));
        receiver.assert_empty(&format!("{case:?} classified generation cancellation"));
    }
}

#[tokio::test]
async fn missing_sender_stamp_cancels_broadcast_before_any_delivery_attempt() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    );
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0010);
    let sender_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0011);
    let recipient_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0012);
    let (sender, mut receiver) = mpsc::channel(1);

    coordinator
        .register_local_client(
            recipient_id,
            Some(room_id),
            ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("register recipient");

    let mut build_message = || None;
    coordinator
        .broadcast_to_room_except_with_borrowed_message(&room_id, &sender_id, &mut build_message)
        .await
        .expect("missing stamp cancels cleanly");

    let unexpected = receiver.try_recv();
    assert!(
        matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)),
        "an unregistered sender must not emit unstamped data"
    );
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        0,
        "cancellation happens before recipient delivery accounting"
    );
}

fn contended_game_data(sender_id: PlayerId) -> ServerMessage {
    ServerMessage::GameData {
        from_player: sender_id,
        data: serde_json::Value::Null,
        seq: Some(1),
        epoch: Some(1),
        class: Some(DeliveryClass::Reliable),
        key: None,
        sender_index: None,
    }
}

#[tokio::test]
async fn boxed_builder_survives_room_routing_contention_exactly_once() {
    let coordinator = InMemoryMessageCoordinator::new();
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0016);
    let sender_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0017);
    let recipient_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0018);
    let (sender, mut receiver) = mpsc::channel(2);
    coordinator
        .register_local_client(
            recipient_id,
            Some(room_id),
            ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("register boxed-builder recipient");

    let held_room = coordinator.room_routing_gates.write(room_id).await;
    let build_calls = Arc::new(AtomicUsize::new(0));
    let calls_for_builder = Arc::clone(&build_calls);
    let mut broadcast = Box::pin(coordinator.broadcast_to_room_except_with_message(
        &room_id,
        &sender_id,
        Box::new(move || {
            calls_for_builder.fetch_add(1, Ordering::Relaxed);
            Some(Arc::new(ServerMessage::Pong))
        }),
    ));
    assert!(
        futures_util::poll!(broadcast.as_mut()).is_pending(),
        "boxed builder must wait for its room's routing fence"
    );
    assert_eq!(
        build_calls.load(Ordering::Relaxed),
        0,
        "contention must not consume the one-shot builder"
    );

    drop(held_room);
    broadcast
        .await
        .expect("boxed builder resumes after routing contention");
    assert_eq!(build_calls.load(Ordering::Relaxed), 1);
    assert!(matches!(
        receiver.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
}

fn spawn_contended_game_data_broadcast(
    coordinator: Arc<InMemoryMessageCoordinator>,
    metrics: Arc<ServerMetrics>,
    room_id: RoomId,
    sender_id: PlayerId,
    calls: Arc<AtomicUsize>,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        let trait_object: &dyn MessageCoordinator = coordinator.as_ref();
        broadcast_game_data_with(
            trait_object,
            metrics.as_ref(),
            &sender_id,
            &room_id,
            move || {
                calls.fetch_add(1, Ordering::Relaxed);
                Some(contended_game_data(sender_id))
            },
        )
        .await
    })
}

#[tokio::test]
async fn healthy_contention_fallback_finishes_without_a_completion_task() {
    for kind in [ControlQueueKind::Classified, ControlQueueKind::Legacy] {
        for binary in [false, true] {
            for recipients in [3, 1, 0] {
                let coordinator = InMemoryMessageCoordinator::new();
                let room = RoomId::new_v4();
                let source = PlayerId::new_v4();
                let (source_sender, mut source_receiver) = mpsc::channel(2);
                coordinator
                    .register_local_client(
                        source,
                        Some(room),
                        ClientDeliveryHandle::new(source_sender, ConnectionCloseSignal::detached()),
                    )
                    .await
                    .unwrap();
                let mut receivers = Vec::new();
                for _ in 0..recipients {
                    let (handle, receiver) = match kind {
                        ControlQueueKind::Legacy => {
                            let (sender, receiver) = mpsc::channel(2);
                            (
                                ClientDeliveryHandle::new(
                                    sender,
                                    ConnectionCloseSignal::detached(),
                                ),
                                ControlReceiver::Legacy(receiver),
                            )
                        }
                        ControlQueueKind::Classified => {
                            let (sender, mut receiver) =
                                crate::coordination::outbound_queue::channel(2, 2);
                            sender.set_protocol_version(3);
                            sender
                                .try_enqueue_transition(
                                    Arc::new(ServerMessage::SpectatorJoined(Box::new(
                                        SpectatorJoinedPayload {
                                            room_id: room,
                                            room_code: "FALL01".into(),
                                            spectator_id: PlayerId::nil(),
                                            game_name: "fallback-control".into(),
                                            current_players: vec![],
                                            current_spectators: vec![],
                                            lobby_state: LobbyState::Lobby,
                                            reason: None,
                                        },
                                    ))),
                                    1,
                                )
                                .unwrap();
                            let baseline = receiver.try_recv().unwrap();
                            assert!(matches!(baseline.payload,
                                crate::coordination::outbound_queue::OutboundPayload::Message(message)
                                    if matches!(message.as_ref(), ServerMessage::SpectatorJoined(payload) if payload.room_id == room)));
                            let mut handle = ClientDeliveryHandle::classified(
                                sender,
                                ConnectionCloseSignal::detached(),
                            );
                            handle.sender = handle.sender.next_generation();
                            (handle, ControlReceiver::Classified(receiver))
                        }
                    };
                    coordinator
                        .register_local_client(PlayerId::new_v4(), Some(room), handle)
                        .await
                        .unwrap();
                    receivers.push(receiver);
                }
                let expected = if binary {
                    ServerMessage::GameDataBinary {
                        from_player: source,
                        encoding: GameDataEncoding::Json,
                        payload: bytes::Bytes::from_static(br#"{"exact":"fallback"}"#),
                        seq: Some(1),
                        epoch: Some(1),
                        class: None,
                        key: None,
                        sender_index: None,
                        codec: None,
                    }
                } else {
                    contended_game_data(source)
                };
                let mut message = Some(expected.clone());
                let calls = AtomicUsize::new(0);
                let mut build = || {
                    calls.fetch_add(1, Ordering::Relaxed);
                    message.take()
                };
                let routes = coordinator.room_players.write().await;
                let mut fallback = coordinator
                    .enqueue_relay_broadcast_after_contention(&room, &source, &mut build);
                assert!(futures_util::poll!(&mut fallback).is_pending());
                assert_eq!(calls.load(Ordering::Relaxed), 0);
                drop(routes);
                let tasks_before = tokio::runtime::Handle::current()
                    .metrics()
                    .num_alive_tasks();
                let result = fallback.await;
                assert_eq!(calls.load(Ordering::Relaxed), 1);
                for receiver in &mut receivers {
                    let received = match receiver {
                        ControlReceiver::Legacy(receiver) => {
                            serde_json::to_value(receiver.try_recv().unwrap().as_ref()).unwrap()
                        }
                        ControlReceiver::Classified(receiver) => {
                            let queued = receiver.try_recv().unwrap();
                            assert_eq!(queued.class(), Some(DeliveryClass::Reliable));
                            match queued.payload {
                                crate::coordination::outbound_queue::OutboundPayload::Data(
                                    delivery,
                                ) => serde_json::to_value(delivery.message()).unwrap(),
                                crate::coordination::outbound_queue::OutboundPayload::Message(
                                    message,
                                ) => serde_json::to_value(message.as_ref()).unwrap(),
                                other => panic!("expected classified gameplay data, got {other:?}"),
                            }
                        }
                    };
                    assert_eq!(received, serde_json::to_value(&expected).unwrap());
                    receiver.assert_empty("healthy fallback delivers exactly once");
                }
                assert_eq!(tokio::runtime::Handle::current().metrics().num_alive_tasks(), tasks_before,
                    "completed queues must not create a completion task: recipients={recipients}, kind={kind:?}, binary={binary}");
                assert!(matches!(
                    result,
                    crate::coordination::RelayEnqueueOutcome::Finished(Ok(()))
                ));
                assert!(coordinator.relay_order_gates.try_write(source).is_some());
                let source_message = source_receiver.try_recv();
                assert!(matches!(
                    source_message,
                    Err(mpsc::error::TryRecvError::Empty)
                ));
            }
        }
    }
}

#[tokio::test]
async fn immediate_owned_broadcast_preserves_builder_across_room_routing_contention() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::new_v4();
    let sender_id = PlayerId::new_v4();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut build_message = || {
        calls.fetch_add(1, Ordering::Relaxed);
        Some(contended_game_data(sender_id))
    };

    let room_players = coordinator.room_players.write().await;
    let outcome = coordinator.try_broadcast_to_room_except_with_borrowed_owned_message(
        &room_id,
        &sender_id,
        &mut build_message,
    );
    assert!(matches!(outcome, ImmediateGameDataBroadcast::Unavailable));
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "a contended try-start must preserve the one-shot builder for fallback"
    );
    let broadcast = spawn_contended_game_data_broadcast(
        Arc::clone(&coordinator),
        Arc::clone(&metrics),
        room_id,
        sender_id,
        Arc::clone(&calls),
    );
    wait_for_counter(
        "trait-object broadcast entered contention fallback",
        10_000,
        || metrics.game_data_messages.load(Ordering::Relaxed) == 1,
    )
    .await;
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert!(!broadcast.is_finished());
    drop(room_players);

    broadcast
        .await
        .expect("contended broadcast task must not panic")
        .expect("async fallback must consume the preserved builder");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        0,
        "an empty room must not create a delivery attempt"
    );
}

#[tokio::test]
async fn immediate_owned_broadcast_releases_room_guard_across_client_routing_contention() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::new_v4();
    let sender_id = PlayerId::new_v4();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut build_message = || {
        calls.fetch_add(1, Ordering::Relaxed);
        Some(contended_game_data(sender_id))
    };

    let clients = coordinator.local_clients.write().await;
    assert!(matches!(
        coordinator.try_broadcast_to_room_except_with_borrowed_owned_message(
            &room_id,
            &sender_id,
            &mut build_message,
        ),
        ImmediateGameDataBroadcast::Unavailable
    ));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let room_players = coordinator
        .room_players
        .try_write()
        .expect("failed second-lock try-start must release its room-routing read guard");
    drop(room_players);

    let broadcast = spawn_contended_game_data_broadcast(
        Arc::clone(&coordinator),
        Arc::clone(&metrics),
        room_id,
        sender_id,
        Arc::clone(&calls),
    );
    wait_for_counter(
        "trait-object broadcast reached client contention",
        10_000,
        || metrics.game_data_messages.load(Ordering::Relaxed) == 1,
    )
    .await;
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert!(!broadcast.is_finished());
    drop(clients);

    broadcast
        .await
        .expect("client-contended broadcast task must not panic")
        .expect("async fallback must consume the builder once");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        0,
        "an empty room must not create a delivery attempt"
    );
}

#[tokio::test(start_paused = true)]
async fn builder_broadcast_backpressure_releases_routing_locks_and_keeps_snapshot() {
    for builder_kind in [
        "boxed",
        "borrowed",
        "borrowed-owned",
        "immediate-borrowed-owned",
    ] {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(5),
            Arc::clone(&metrics),
        ));
        let room_id = RoomId::new_v4();
        let sender_id = PlayerId::new_v4();
        let recipient_id = PlayerId::new_v4();
        let healthy_id = PlayerId::new_v4();
        let late_joiner_id = PlayerId::new_v4();
        let mut classified_receivers = Vec::new();
        for player_id in [recipient_id, healthy_id] {
            let (sender, mut receiver) = crate::coordination::outbound_queue::channel(1, 1);
            sender.set_protocol_version(3);
            sender.set_game_data_format(GameDataEncoding::Json);
            assert!(sender.delivery_classes_enabled());
            let mut handle =
                ClientDeliveryHandle::classified(sender, ConnectionCloseSignal::detached());
            handle.sender = handle.sender.next_generation();
            assert_eq!(
                handle.sender.relay_projection(),
                Some(
                    crate::coordination::outbound_queue::RecipientWireProfile::legacy(
                        true,
                        GameDataEncoding::Json
                    )
                )
            );
            let transition = Arc::new(ServerMessage::SpectatorJoined(Box::new(
                SpectatorJoinedPayload {
                    room_id,
                    room_code: "CACHE1".to_string(),
                    spectator_id: player_id,
                    game_name: "relay-cache-test".to_string(),
                    current_players: Vec::new(),
                    current_spectators: Vec::new(),
                    lobby_state: LobbyState::Waiting,
                    reason: None,
                },
            )));
            let transition_outcome = handle
                .sender
                .try_send(transition, Some(room_id))
                .expect("establish the classified recipient's room scope");
            assert!(transition_outcome.enqueued);
            let transition = receiver
                .try_recv()
                .expect("drain the classified room-scope transition");
            assert!(matches!(
                transition.payload,
                crate::coordination::outbound_queue::OutboundPayload::Message(_)
            ));
            if player_id == recipient_id {
                let prefill_outcome = handle
                    .sender
                    .try_send(
                        Arc::new(ServerMessage::GameData {
                            from_player: sender_id,
                            data: serde_json::json!({"seq": 1}),
                            seq: Some(1),
                            epoch: Some(1),
                            class: Some(DeliveryClass::Reliable),
                            key: None,
                            sender_index: None,
                        }),
                        Some(room_id),
                    )
                    .expect("prefill the selected recipient's classified data queue");
                assert!(prefill_outcome.enqueued);
            }
            coordinator
                .register_local_client(player_id, Some(room_id), handle)
                .await
                .expect("register a classified relay recipient");
            classified_receivers.push((player_id, receiver));
        }

        let mut broadcast = {
            let coordinator = Arc::clone(&coordinator);
            tokio::spawn(async move {
                if builder_kind == "borrowed" {
                    let mut build_message = || {
                        Some(Arc::new(ServerMessage::GameData {
                            from_player: sender_id,
                            data: serde_json::json!({"seq": 2}),
                            seq: Some(2),
                            epoch: Some(1),
                            class: Some(DeliveryClass::Reliable),
                            key: None,
                            sender_index: None,
                        }))
                    };
                    coordinator
                        .broadcast_to_room_except_with_borrowed_message(
                            &room_id,
                            &sender_id,
                            &mut build_message,
                        )
                        .await
                } else if matches!(builder_kind, "borrowed-owned" | "immediate-borrowed-owned") {
                    let mut build_message = || {
                        Some(ServerMessage::GameData {
                            from_player: sender_id,
                            data: serde_json::json!({"seq": 2}),
                            seq: Some(2),
                            epoch: Some(1),
                            class: Some(DeliveryClass::Reliable),
                            key: None,
                            sender_index: None,
                        })
                    };
                    if builder_kind == "immediate-borrowed-owned" {
                        match coordinator.try_broadcast_to_room_except_with_borrowed_owned_message(
                            &room_id,
                            &sender_id,
                            &mut build_message,
                        ) {
                            ImmediateGameDataBroadcast::Pending(completion) => {
                                completion.await;
                                Ok(())
                            }
                            ImmediateGameDataBroadcast::Complete => Ok(()),
                            ImmediateGameDataBroadcast::Unavailable
                            | ImmediateGameDataBroadcast::OrderingBlocked(_) => {
                                panic!("uncontended immediate broadcast must acquire routing")
                            }
                        }
                    } else {
                        coordinator
                            .broadcast_to_room_except_with_borrowed_owned_message(
                                &room_id,
                                &sender_id,
                                &mut build_message,
                            )
                            .await
                    }
                } else {
                    coordinator
                        .broadcast_to_room_except_with_message(
                            &room_id,
                            &sender_id,
                            Box::new(|| {
                                Some(Arc::new(ServerMessage::GameData {
                                    from_player: sender_id,
                                    data: serde_json::json!({"seq": 2}),
                                    seq: Some(2),
                                    epoch: Some(1),
                                    class: Some(DeliveryClass::Reliable),
                                    key: None,
                                    sender_index: None,
                                }))
                            }),
                        )
                        .await
                }
            })
        };
        wait_for_counter("builder broadcast reached backpressure", 10_000, || {
            metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed)
                == 1
        })
        .await;

        let (late_joiner_tx, mut late_joiner_rx) = mpsc::channel(1);
        tokio::time::timeout(
            Duration::from_millis(10),
            coordinator.register_local_client(
                late_joiner_id,
                Some(room_id),
                ClientDeliveryHandle::new(late_joiner_tx, ConnectionCloseSignal::detached()),
            ),
        )
        .await
        .unwrap_or_else(|_| {
            panic!("{builder_kind} builder held routing locks across its capacity wait")
        })
        .expect("late joiner registration must succeed during capacity wait");
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut broadcast)
                .await
                .is_err(),
            "builder broadcast must still be waiting for the original recipient"
        );

        let (_, recipient_rx) = classified_receivers
            .iter_mut()
            .find(|(player_id, _)| *player_id == recipient_id)
            .expect("backpressured recipient receiver must exist");
        let prefill = recipient_rx
            .try_recv()
            .expect("original recipient prefill must still be queued");
        assert_eq!(prefill.class(), Some(DeliveryClass::Reliable));
        assert!(
            matches!(
                prefill.payload,
                crate::coordination::outbound_queue::OutboundPayload::Message(message)
                    if matches!(message.as_ref(), ServerMessage::GameData { seq: Some(1), .. })
            ),
            "original recipient prefill changed while the relay waited"
        );
        broadcast
            .await
            .expect("builder broadcast task must not panic")
            .expect("builder broadcast must complete after capacity returns");
        let mut observed_delivery = None;
        for (player_id, receiver) in &mut classified_receivers {
            let relayed = receiver
                .try_recv()
                .unwrap_or_else(|error| panic!("recipient {player_id} lost relay: {error:?}"));
            let crate::coordination::outbound_queue::OutboundPayload::Data(delivery) =
                relayed.payload
            else {
                panic!("{builder_kind} relay lost its shared carrier");
            };
            assert!(matches!(
                delivery.message(),
                ServerMessage::GameData { seq: Some(2), .. }
            ));
            if let Some(expected) = &observed_delivery {
                assert!(
                    delivery.shares_relay_carrier_with(expected),
                    "{builder_kind} relay recipients must share one carrier through retry"
                );
            } else {
                observed_delivery = Some(delivery);
            }
        }
        let unexpected = late_joiner_rx.try_recv();
        assert!(
            matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)),
            "late joiner must not enter the already-started routing snapshot"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_unroute_captures_every_stamp_allocated_before_player_left() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let connection_manager = Arc::new(ConnectionManager::new(
        usize::MAX,
        8,
        metrics,
        coordinator.clone(),
        false,
        (u32::MAX, Duration::from_secs(60)),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0013);
    let sender_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0014);
    let recipient_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0015);
    let addr = "127.0.0.1:41000".parse().expect("test address");
    let (sender_tx, _sender_rx) = mpsc::channel(4);
    connection_manager
        .connect_test_client(sender_id, sender_tx, addr)
        .await;
    connection_manager
        .assign_client_to_room(&sender_id, room_id)
        .await;
    let (recipient_tx, mut recipient_rx) = mpsc::channel(4);
    connection_manager
        .connect_test_client(recipient_id, recipient_tx, addr)
        .await;
    connection_manager
        .assign_client_to_room(&recipient_id, room_id)
        .await;

    let (stamp_allocated_tx, stamp_allocated_rx) = tokio::sync::oneshot::channel();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let relay_task = {
        let coordinator = Arc::clone(&coordinator);
        let connection_manager = Arc::clone(&connection_manager);
        let release = Arc::clone(&release);
        tokio::spawn(async move {
            let mut build_once = Some(move || {
                let stamp = connection_manager
                    .next_relay_stamp_in_room(&sender_id, &room_id)
                    .expect("sender remains routed during allocation");
                stamp_allocated_tx
                    .send(())
                    .expect("test waits for stamp allocation");
                let (released, wake) = &*release;
                let mut released = released.lock().expect("release lock");
                while !*released {
                    released = wake.wait(released).expect("release wait");
                }
                Some(Arc::new(ServerMessage::GameData {
                    from_player: sender_id,
                    data: serde_json::json!({"n": stamp.seq}),
                    seq: Some(stamp.seq),
                    epoch: Some(stamp.epoch),
                    class: None,
                    key: None,
                    sender_index: None,
                }))
            });
            let mut build_message = move || build_once.take().and_then(|build| build());
            coordinator
                .broadcast_to_room_except_with_borrowed_message(
                    &room_id,
                    &sender_id,
                    &mut build_message,
                )
                .await
        })
    };
    stamp_allocated_rx
        .await
        .expect("relay reaches allocation boundary");

    let mut unroute_task = {
        let coordinator = Arc::clone(&coordinator);
        let connection_manager = Arc::clone(&connection_manager);
        tokio::spawn(async move {
            coordinator
                .unroute_local_client_with_tail(
                    sender_id,
                    room_id,
                    Box::new(move || {
                        connection_manager
                            .clear_room_assignment_with_tail(&sender_id, &room_id)
                            .map(|(delivery, stamp)| (delivery, stamp.epoch, stamp.seq))
                    }),
                )
                .await
        })
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut unroute_task)
            .await
            .is_err(),
        "terminal unroute must wait for a relay that already owns the routing snapshot"
    );

    {
        let (released, wake) = &*release;
        *released.lock().expect("release lock") = true;
        wake.notify_all();
    }
    relay_task
        .await
        .expect("relay task should not panic")
        .expect("relay should commit");
    assert_eq!(
        unroute_task
            .await
            .expect("unroute task should not panic")
            .expect("unroute should succeed"),
        Some((1, 1)),
        "PlayerLeft tail covers the last relay allocated before unroute"
    );
    assert!(matches!(
        recipient_rx.recv().await.as_deref(),
        Some(ServerMessage::GameData {
            seq: Some(1),
            epoch: Some(1),
            ..
        })
    ));
    assert_eq!(
        connection_manager.next_relay_stamp_in_room(&sender_id, &room_id),
        None,
        "no old-room stamp can be allocated after terminal unroute"
    );
}

#[tokio::test]
async fn registration_replaces_the_players_room_routing_scope() {
    let coordinator = InMemoryMessageCoordinator::new();
    let player_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0020);
    let room_a = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0021);
    let room_b = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0022);
    let (sender, mut receiver) = mpsc::channel(4);
    let delivery = ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached());

    coordinator
        .register_local_client(player_id, Some(room_a), delivery.clone())
        .await
        .expect("register player in first room");
    coordinator
        .register_local_client(player_id, None, delivery.clone())
        .await
        .expect("clear player room routing");
    coordinator
        .broadcast_to_room(&room_a, Arc::new(ServerMessage::Pong))
        .await
        .expect("broadcast to former room");

    let unexpected = receiver.try_recv();
    assert!(
        matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)),
        "clearing room routing must remove the player from the former room"
    );

    coordinator
        .register_local_client(player_id, Some(room_b), delivery)
        .await
        .expect("register player in replacement room");
    coordinator
        .broadcast_to_room(&room_a, Arc::new(ServerMessage::Pong))
        .await
        .expect("broadcast to stale room after replacement");
    coordinator
        .broadcast_to_room(&room_b, Arc::new(ServerMessage::Pong))
        .await
        .expect("broadcast to replacement room");

    let delivered = receiver.recv().await.expect("replacement room delivery");
    assert!(matches!(*delivered, ServerMessage::Pong));
    let unexpected = receiver.try_recv();
    assert!(
        matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)),
        "the stale room must not contribute a second delivery"
    );
}

#[tokio::test]
async fn stale_terminal_unroute_preserves_new_room_route() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let connections = Arc::new(ConnectionManager::new(
        usize::MAX,
        8,
        metrics,
        coordinator.clone(),
        false,
        (u32::MAX, Duration::from_secs(60)),
    ));
    let player_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0023);
    let room_a = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0024);
    let room_b = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0025);
    let addr = "127.0.0.1:41000".parse().expect("test address");
    let (sender, mut receiver) = mpsc::channel(4);
    let delivery = ClientDeliveryHandle::new(sender.clone(), ConnectionCloseSignal::detached());
    connections
        .connect_test_client(player_id, sender, addr)
        .await;
    connections.assign_client_to_room(&player_id, room_a).await;
    coordinator
        .register_local_client(player_id, Some(room_a), delivery.clone())
        .await
        .expect("register first room route");
    connections.assign_client_to_room(&player_id, room_b).await;
    coordinator
        .register_local_client(player_id, Some(room_b), delivery)
        .await
        .expect("register new room route");

    let tail = coordinator
        .unroute_local_client_with_tail(
            player_id,
            room_a,
            Box::new(|| {
                connections
                    .clear_room_assignment_with_tail(&player_id, &room_a)
                    .map(|(delivery, stamp)| (delivery, stamp.epoch, stamp.seq))
            }),
        )
        .await
        .expect("stale terminal unroute");
    assert_eq!(tail, None, "a foreign room has no terminal watermark");
    assert_eq!(connections.get_client_room(&player_id), Some(room_b));
    assert_eq!(
        coordinator
            .routed_player_ids(&room_b)
            .await
            .expect("new room routes"),
        Some(vec![player_id]),
        "stale unroute must preserve the live room route"
    );
    coordinator
        .broadcast_to_room(&room_b, Arc::new(ServerMessage::Pong))
        .await
        .expect("send to new room");
    let room_delivery = receiver.try_recv();
    assert!(matches!(room_delivery.as_deref(), Ok(ServerMessage::Pong)));

    let lobby_delivery = connections
        .clear_room_assignment(&player_id)
        .expect("live player remains connected");
    coordinator
        .register_local_client(player_id, None, lobby_delivery)
        .await
        .expect("route live player to lobby");
    let lobby_tail = coordinator
        .unroute_local_client_with_tail(
            player_id,
            room_a,
            Box::new(|| {
                connections
                    .clear_room_assignment_with_tail(&player_id, &room_a)
                    .map(|(delivery, stamp)| (delivery, stamp.epoch, stamp.seq))
            }),
        )
        .await
        .expect("stale terminal unroute after lobby move");
    assert_eq!(lobby_tail, None);
    assert_eq!(connections.get_client_room(&player_id), None);
    coordinator
        .send_to_player(&player_id, Arc::new(ServerMessage::Pong))
        .await
        .expect("live lobby delivery");
    let lobby_response = receiver.try_recv();
    assert!(matches!(lobby_response.as_deref(), Ok(ServerMessage::Pong)));
    coordinator
        .unregister_local_client(&player_id)
        .await
        .expect("unregister lobby client");
    assert!(
        !coordinator
            .try_send_to_player(&player_id, Arc::new(ServerMessage::Pong))
            .await
            .expect("closed client cannot receive"),
        "explicit unregister removes the retained direct route"
    );
}

#[tokio::test]
async fn opposite_room_reroutes_use_canonical_lock_order_and_unique_routes() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let room_a = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0025);
    let room_b = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0026);
    let player_a = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0027);
    let player_b = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0028);
    let (sender_a, _receiver_a) = mpsc::channel(2);
    let (sender_b, _receiver_b) = mpsc::channel(2);
    let delivery_a = ClientDeliveryHandle::new(sender_a, ConnectionCloseSignal::detached());
    let delivery_b = ClientDeliveryHandle::new(sender_b, ConnectionCloseSignal::detached());
    coordinator
        .register_local_client(player_a, Some(room_a), delivery_a.clone())
        .await
        .expect("register first source route");
    coordinator
        .register_local_client(player_b, Some(room_b), delivery_b.clone())
        .await
        .expect("register second source route");

    // Inspect the exact production acquisition order before the concurrency
    // witness. A source-then-destination mutant would report opposite orders
    // here even if the scheduler happened to run one reroute to completion.
    let first_order = coordinator
        .lock_player_routing_write(player_a, Some(room_b))
        .await;
    assert_eq!(
        first_order
            ._rooms
            .iter()
            .flatten()
            .map(|guard| guard._gate.key)
            .collect::<Vec<_>>(),
        vec![room_a, room_b]
    );
    drop(first_order);
    let second_order = coordinator
        .lock_player_routing_write(player_b, Some(room_a))
        .await;
    assert_eq!(
        second_order
            ._rooms
            .iter()
            .flatten()
            .map(|guard| guard._gate.key)
            .collect::<Vec<_>>(),
        vec![room_a, room_b]
    );
    drop(second_order);

    let move_a = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            coordinator
                .register_local_client(player_a, Some(room_b), delivery_a)
                .await
        })
    };
    let move_b = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            coordinator
                .register_local_client(player_b, Some(room_a), delivery_b)
                .await
        })
    };
    let (move_a, move_b) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(move_a, move_b)
    })
    .await
    .expect("opposite reroutes must not deadlock");
    move_a
        .expect("first reroute task must not panic")
        .expect("first reroute must succeed");
    move_b
        .expect("second reroute task must not panic")
        .expect("second reroute must succeed");

    assert_eq!(
        coordinator
            .routed_player_ids(&room_a)
            .await
            .expect("read room-A routes"),
        Some(vec![player_b])
    );
    assert_eq!(
        coordinator
            .routed_player_ids(&room_b)
            .await
            .expect("read room-B routes"),
        Some(vec![player_a])
    );
}

#[tokio::test]
async fn inactive_routing_gates_are_reclaimed_after_last_route() {
    let coordinator = InMemoryMessageCoordinator::new();
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0029);
    let player_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_002A);
    let (sender, _receiver) = mpsc::channel(2);
    coordinator
        .register_local_client(
            player_id,
            Some(room_id),
            ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("register route that retains its room gate");
    assert_eq!(
        coordinator
            .room_routing_gates
            .inner
            .active
            .lock()
            .expect("active room-gate directory lock")
            .len(),
        1
    );
    let first_gate = coordinator.room_routing_gates.gate(room_id);
    let second_gate = coordinator.room_routing_gates.gate(room_id);
    assert!(
        Arc::ptr_eq(&first_gate, &second_gate),
        "an active room must reuse one stable gate on the relay hot path"
    );
    drop(first_gate);
    drop(second_gate);

    coordinator
        .unregister_local_client(&player_id)
        .await
        .expect("remove the last routed member");
    assert!(coordinator
        .room_routing_gates
        .inner
        .active
        .lock()
        .expect("active room-gate directory lock")
        .is_empty());
    assert!(coordinator.room_routing_gates.inner.gates.is_empty());
    assert!(coordinator.player_routing_gates.inner.gates.is_empty());
}

#[test]
fn stale_routing_gate_cleanup_cannot_delete_a_replacement() {
    let registry = RoutingGateRegistry::default();
    let key = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_002B);
    let stale = registry.gate(key);
    let replacement = Arc::new(RoutingGate::new(key, Arc::downgrade(&registry.inner)));
    registry
        .inner
        .gates
        .insert(key, Arc::downgrade(&replacement));

    drop(stale);

    let resolved = registry.gate(key);
    assert!(
        Arc::ptr_eq(&resolved, &replacement),
        "a stale destructor must not remove the replacement gate"
    );
}

fn relay_frame(from_player: PlayerId, seq: u64) -> ServerMessage {
    ServerMessage::GameData {
        from_player,
        data: serde_json::json!({"seq": seq}),
        seq: Some(seq),
        epoch: Some(1),
        class: None,
        key: None,
        sender_index: None,
    }
}

fn relay_now(
    coordinator: &InMemoryMessageCoordinator,
    room: RoomId,
    from_player: PlayerId,
    seq: u64,
) -> &'static str {
    let mut message = Some(relay_frame(from_player, seq));
    let mut build = || message.take();
    match coordinator.try_broadcast_to_room_except_with_borrowed_owned_message(
        &room,
        &from_player,
        &mut build,
    ) {
        ImmediateGameDataBroadcast::Complete => "complete",
        ImmediateGameDataBroadcast::Pending(_) => "pending",
        ImmediateGameDataBroadcast::Unavailable => "unavailable",
        ImmediateGameDataBroadcast::OrderingBlocked(_) => "ordering blocked",
    }
}

/// Every queued relay frame as (sender, seq). The queue must then be empty
/// while routed, or closed when no route holds its sender.
fn drain_relay_frames(
    receiver: &mut mpsc::Receiver<Arc<ServerMessage>>,
    routed: bool,
) -> Vec<(PlayerId, Option<u64>)> {
    let mut frames = Vec::new();
    loop {
        match receiver.try_recv() {
            Ok(frame) => match frame.as_ref() {
                ServerMessage::GameData {
                    from_player, seq, ..
                } => frames.push((*from_player, *seq)),
                other => {
                    panic!("a room member got a frame that is not relayed game data: {other:?}")
                }
            },
            Err(mpsc::error::TryRecvError::Empty) => {
                assert!(
                    routed,
                    "a member that left must have no route holding its queue"
                );
                return frames;
            }
            Err(mpsc::error::TryRecvError::Disconnected) => {
                assert!(!routed, "a routed member's queue must stay open");
                return frames;
            }
        }
    }
}

async fn route_room_members(
    coordinator: &InMemoryMessageCoordinator,
    room: RoomId,
    count: usize,
) -> Vec<(PlayerId, mpsc::Receiver<Arc<ServerMessage>>)> {
    let mut members = Vec::with_capacity(count);
    for _ in 0..count {
        let player = PlayerId::new_v4();
        let (sender, receiver) = mpsc::channel(1_024);
        coordinator
            .register_local_client(
                player,
                Some(room),
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            )
            .await
            .expect("route a room member");
        members.push((player, receiver));
    }
    members
}

/// Issue #2017: once a room has relayed, its relays take no server-wide route
/// lock. The test holds both server-wide route maps for writing and relays
/// from every member on a multi-thread runtime; each relay starts at once.
/// Before #2017 each relay took `try_read` on both maps, so here it fell back
/// to the contention path and waited for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn warm_room_relays_take_no_server_wide_route_lock() {
    const MEMBERS: usize = 8;
    const FRAMES: u64 = 16;
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let room = RoomId::new_v4();
    let mut members = route_room_members(&coordinator, room, MEMBERS).await;
    let first = members[0].0;
    assert_eq!(relay_now(&coordinator, room, first, 0), "complete");

    let room_players = coordinator.room_players.write().await;
    let clients = coordinator.local_clients.write().await;
    let relays: Vec<_> = members
        .iter()
        .map(|(player, _)| {
            let coordinator = Arc::clone(&coordinator);
            let player = *player;
            tokio::spawn(async move {
                (1..=FRAMES)
                    .map(|seq| relay_now(&coordinator, room, player, seq))
                    .find(|outcome| *outcome != "complete")
            })
        })
        .collect();
    for relay in relays {
        let blocked = tokio::time::timeout(Duration::from_secs(5), relay)
            .await
            .expect("a warm relay must not wait")
            .expect("the relay task finishes");
        assert_eq!(blocked, None, "a warm relay must start at once");
    }
    drop(clients);
    drop(room_players);

    for (player, receiver) in &mut members {
        let frames = drain_relay_frames(receiver, true);
        assert!(
            frames.iter().all(|(from_player, _)| from_player != player),
            "no member gets its own frames"
        );
        let expected = (MEMBERS - 1) * usize::try_from(FRAMES).expect("16 frames fit a usize")
            + usize::from(*player != first);
        assert_eq!(
            frames.len(),
            expected,
            "every member gets every other member's frames"
        );
    }
}

/// Issue #2017: a route change clears the room's snapshot, so the next relay
/// reaches a member that joined and skips a member that left.
#[tokio::test]
async fn room_route_snapshot_follows_joins_and_leaves() {
    let coordinator = InMemoryMessageCoordinator::new();
    let room = RoomId::new_v4();
    let mut members = route_room_members(&coordinator, room, 2).await;
    let (sender, _) = &members[0];
    let sender = *sender;
    assert_eq!(relay_now(&coordinator, room, sender, 1), "complete");

    let mut joined = route_room_members(&coordinator, room, 1).await;
    assert_eq!(relay_now(&coordinator, room, sender, 2), "complete");
    assert_eq!(
        drain_relay_frames(&mut joined[0].1, true),
        vec![(sender, Some(2))],
        "a member that joined after the snapshot gets the next relay"
    );

    let left = members[1].0;
    coordinator
        .unregister_local_client(&left)
        .await
        .expect("unroute a member");
    assert_eq!(relay_now(&coordinator, room, sender, 3), "complete");
    assert_eq!(
        drain_relay_frames(&mut members[1].1, false),
        vec![(sender, Some(1)), (sender, Some(2))],
        "a member that left gets no relay after its leave, and no route keeps its queue open"
    );
    assert_eq!(
        drain_relay_frames(&mut joined[0].1, true),
        vec![(sender, Some(3))],
        "the remaining member still gets relays"
    );
    assert_eq!(
        drain_relay_frames(&mut members[0].1, true),
        Vec::new(),
        "the sender gets none of its own relays"
    );
}

/// Issue #2017: the routing gate directory locks one shard per lookup, so a
/// held directory entry does not stall another key's lookup. Before #2017 a
/// lookup took one server-wide mutex, so every other relayed frame waited.
#[test]
fn a_held_gate_directory_entry_does_not_stall_another_keys_lookup() {
    let registry = RoutingGateRegistry::default();
    let held_key = uuid::Uuid::new_v4();
    let held_gate = registry.gate(held_key);
    let held_entry = registry
        .inner
        .gates
        .get_mut(&held_key)
        .expect("the live gate has a directory entry");
    // A key whose shard is free: `try_get` reports a locked shard without
    // blocking.
    let other = loop {
        let candidate = uuid::Uuid::new_v4();
        if !registry.inner.gates.try_get(&candidate).is_locked() {
            break candidate;
        }
    };
    let (done, finished) = std::sync::mpsc::channel();
    let lookup = registry.clone();
    let worker = std::thread::spawn(move || {
        let gate = lookup.gate(other);
        let _ = done.send(gate.key);
    });
    assert_eq!(
        finished
            .recv_timeout(std::time::Duration::from_secs(5))
            .ok(),
        Some(other),
        "another key's lookup must not wait for the held entry"
    );
    drop(held_entry);
    drop(held_gate);
    worker.join().expect("the lookup thread finishes");
}

#[tokio::test(start_paused = true)]
async fn initial_room_transitions_wait_for_capacity_before_taking_routing_locks() {
    // This test owns the deadline boundary. Full-suite Miri execution can
    // consume a real one-second timeout while the queue is intentionally full.
    for async_builder in [false, true] {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(1),
            Arc::clone(&metrics),
        ));
        let room_id = RoomId::new_v4();
        let stable_id = PlayerId::new_v4();
        let joining_id = PlayerId::new_v4();
        let (stable_sender, mut stable_receiver) = mpsc::channel(4);
        coordinator
            .register_local_client(
                stable_id,
                Some(room_id),
                ClientDeliveryHandle::new(stable_sender, ConnectionCloseSignal::detached()),
            )
            .await
            .expect("register stable room member");

        let (joining_sender, mut joining_receiver) = mpsc::channel(1);
        joining_sender
            .try_send(Arc::new(ServerMessage::Pong))
            .expect("fill the one-slot transition queue");
        let joining_delivery =
            ClientDeliveryHandle::new(joining_sender, ConnectionCloseSignal::detached());
        let mut registration = {
            let coordinator = Arc::clone(&coordinator);
            tokio::spawn(async move {
                if async_builder {
                    coordinator
                        .register_local_client_with_initial_message_async(
                            joining_id,
                            room_id,
                            joining_delivery,
                            &|| true,
                            None,
                            None,
                            Box::new(|_| Box::pin(async { Ok(Arc::new(ServerMessage::Pong)) })),
                        )
                        .await
                } else {
                    coordinator
                        .register_local_client_with_initial_message(
                            joining_id,
                            room_id,
                            joining_delivery,
                            Box::new(|| Arc::new(ServerMessage::Pong)),
                        )
                        .await
                }
            })
        };
        wait_for_counter(
            "initial transition reached queue backpressure",
            10_000,
            || {
                metrics
                    .websocket_backpressure_events
                    .load(Ordering::Relaxed)
                    == 1
            },
        )
        .await;

        coordinator
            .broadcast_to_room(&room_id, Arc::new(ServerMessage::Pong))
            .await
            .expect("existing member broadcast is not blocked by baseline capacity");
        assert!(matches!(
            stable_receiver.recv().await.as_deref(),
            Some(ServerMessage::Pong)
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut registration)
                .await
                .is_err(),
            "registration still waits for its reserved initial-frame capacity"
        );

        assert!(matches!(
            joining_receiver.recv().await.as_deref(),
            Some(ServerMessage::Pong)
        ));
        assert_eq!(
            registration
                .await
                .expect("registration task should not panic")
                .expect("registration should succeed"),
            crate::coordination::DeliveryOutcome::Delivered
        );
        assert!(matches!(
            joining_receiver.recv().await.as_deref(),
            Some(ServerMessage::Pong)
        ));

        coordinator
            .broadcast_to_room(&room_id, Arc::new(ServerMessage::Pong))
            .await
            .expect("new member becomes routable after its baseline commits");
        assert!(matches!(
            stable_receiver.recv().await.as_deref(),
            Some(ServerMessage::Pong)
        ));
        assert!(matches!(
            joining_receiver.recv().await.as_deref(),
            Some(ServerMessage::Pong)
        ));
    }
}

#[tokio::test]
async fn paused_initial_builder_only_blocks_its_room() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let room_a = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0320);
    let room_b = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0321);
    let stable_a = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0322);
    let joining_a = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0323);
    let player_b = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0324);
    let (stable_a_sender, mut stable_a_receiver) = mpsc::channel(4);
    coordinator
        .register_local_client(
            stable_a,
            Some(room_a),
            ClientDeliveryHandle::new(stable_a_sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("register stable room-A member");

    let builder_entered = Arc::new(Notify::new());
    let release_builder = Arc::new(Notify::new());
    let (joining_a_sender, mut joining_a_receiver) = mpsc::channel(4);
    let initial_registration = {
        let coordinator = Arc::clone(&coordinator);
        let builder_entered = Arc::clone(&builder_entered);
        let release_builder = Arc::clone(&release_builder);
        tokio::spawn(async move {
            coordinator
                .register_local_client_with_initial_message_async(
                    joining_a,
                    room_a,
                    ClientDeliveryHandle::new(joining_a_sender, ConnectionCloseSignal::detached()),
                    &|| true,
                    None,
                    None,
                    Box::new(move |routed_players| {
                        Box::pin(async move {
                            assert_eq!(routed_players, vec![stable_a, joining_a]);
                            builder_entered.notify_one();
                            release_builder.notified().await;
                            Ok(Arc::new(ServerMessage::Pong))
                        })
                    }),
                )
                .await
        })
    };
    builder_entered.notified().await;

    let (sender_b, mut receiver_b) = mpsc::channel(2);
    let mut room_b_registration = Box::pin(coordinator.register_local_client(
        player_b,
        Some(room_b),
        ClientDeliveryHandle::new(sender_b, ConnectionCloseSignal::detached()),
    ));
    match futures_util::poll!(room_b_registration.as_mut()) {
        std::task::Poll::Ready(result) => {
            result.expect("room-B registration must ignore room-A baseline builder")
        }
        std::task::Poll::Pending => {
            panic!("room-A baseline builder blocked unrelated room-B routing")
        }
    }
    coordinator
        .broadcast_to_room(&room_b, Arc::new(ServerMessage::Pong))
        .await
        .expect("room-B relay remains independent from room-A baseline builder");
    let room_b_message = receiver_b
        .try_recv()
        .expect("room-B relay completes before room-A builder release");
    assert!(matches!(room_b_message.as_ref(), ServerMessage::Pong));

    let mut room_a_broadcast =
        Box::pin(coordinator.broadcast_to_room(&room_a, Arc::new(ServerMessage::RoomLeft)));
    assert!(
        futures_util::poll!(room_a_broadcast.as_mut()).is_pending(),
        "room-A relay snapshot must wait until its initial baseline is committed"
    );

    release_builder.notify_one();
    assert_eq!(
        initial_registration
            .await
            .expect("room-A initial registration task must not panic")
            .expect("room-A initial registration must succeed"),
        DeliveryOutcome::Delivered
    );
    room_a_broadcast
        .await
        .expect("room-A relay resumes after baseline commit");
    assert!(matches!(
        joining_a_receiver
            .recv()
            .await
            .expect("joining member receives its initial baseline")
            .as_ref(),
        ServerMessage::Pong
    ));
    assert!(matches!(
        stable_a_receiver
            .recv()
            .await
            .expect("stable room-A member receives post-baseline relay")
            .as_ref(),
        ServerMessage::RoomLeft
    ));
    assert!(matches!(
        joining_a_receiver
            .recv()
            .await
            .expect("joining room-A member receives post-baseline relay")
            .as_ref(),
        ServerMessage::RoomLeft
    ));
}

#[tokio::test]
async fn canceled_and_failed_initial_builders_release_the_room_gate() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0325);
    let stable_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0326);
    let canceled_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0327);
    let failed_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0328);
    let (stable_sender, mut stable_receiver) = mpsc::channel(4);
    coordinator
        .register_local_client(
            stable_id,
            Some(room_id),
            ClientDeliveryHandle::new(stable_sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("register stable member");

    let builder_entered = Arc::new(Notify::new());
    let never_release = Arc::new(Notify::new());
    let (canceled_sender, _canceled_receiver) = mpsc::channel(2);
    let canceled_registration = {
        let coordinator = Arc::clone(&coordinator);
        let builder_entered = Arc::clone(&builder_entered);
        let never_release = Arc::clone(&never_release);
        tokio::spawn(async move {
            coordinator
                .register_local_client_with_initial_message_async(
                    canceled_id,
                    room_id,
                    ClientDeliveryHandle::new(canceled_sender, ConnectionCloseSignal::detached()),
                    &|| true,
                    None,
                    None,
                    Box::new(move |_| {
                        Box::pin(async move {
                            builder_entered.notify_one();
                            never_release.notified().await;
                            Ok(Arc::new(ServerMessage::Pong))
                        })
                    }),
                )
                .await
        })
    };
    builder_entered.notified().await;
    canceled_registration.abort();
    assert!(canceled_registration
        .await
        .expect_err("registration task must be canceled")
        .is_cancelled());

    let (failed_sender, _failed_receiver) = mpsc::channel(2);
    let error = coordinator
        .register_local_client_with_initial_message_async(
            failed_id,
            room_id,
            ClientDeliveryHandle::new(failed_sender, ConnectionCloseSignal::detached()),
            &|| true,
            None,
            None,
            Box::new(|_| Box::pin(async { anyhow::bail!("injected baseline failure") })),
        )
        .await
        .expect_err("failed baseline must propagate its error");
    assert!(error.to_string().contains("injected baseline failure"));

    assert_eq!(
        coordinator
            .routed_player_ids(&room_id)
            .await
            .expect("read routes after canceled/failed builders"),
        Some(vec![stable_id])
    );
    coordinator
        .broadcast_to_room(&room_id, Arc::new(ServerMessage::Pong))
        .await
        .expect("same-room relay resumes after canceled/failed builders");
    assert!(matches!(
        stable_receiver.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
}

#[tokio::test(start_paused = true)]
/// #1455/#1456: a timed-out old send must not prune a replacement route.
async fn slow_consumer_timeout_does_not_remove_a_replacement_connection() {
    for room_scoped in [false, true] {
        let room_id = RoomId::from_u128(77);
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(5),
            Arc::clone(&metrics),
        ));
        let player_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0023);

        let (old_sender, _old_receiver) = mpsc::channel(1);
        old_sender
            .try_send(Arc::new(ServerMessage::Pong))
            .expect("pre-fill replaced connection");
        let (old_close, mut old_close_listener) = ConnectionCloseSignal::channel();
        coordinator
            .register_local_client(
                player_id,
                Some(room_id),
                ClientDeliveryHandle::new(old_sender, old_close),
            )
            .await
            .expect("register old connection");

        let timed_out_send = {
            let coordinator = Arc::clone(&coordinator);
            tokio::spawn(async move {
                if room_scoped {
                    assert!(
                        !coordinator
                            .send_to_player_in_room(
                                &player_id,
                                &room_id,
                                Arc::new(ServerMessage::Pong)
                            )
                            .await?
                    );
                    Ok(())
                } else {
                    coordinator
                        .send_to_player(&player_id, Arc::new(ServerMessage::Pong))
                        .await
                }
            })
        };
        wait_for_counter("old connection reached backpressure", 10_000, || {
            metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed)
                == 1
        })
        .await;

        let (replacement_sender, mut replacement_receiver) = mpsc::channel(2);
        coordinator
            .register_local_client(
                player_id,
                Some(room_id),
                ClientDeliveryHandle::new(replacement_sender, ConnectionCloseSignal::detached()),
            )
            .await
            .expect("register replacement connection");

        tokio::time::advance(Duration::from_secs(6)).await;
        timed_out_send
            .await
            .expect("timed-out send task should not panic")
            .expect("timed-out send should finish cleanly");
        assert_eq!(
            old_close_listener.closed().await,
            Some(crate::coordination::CloseReason::SlowConsumer)
        );

        if room_scoped {
            assert!(coordinator
                .send_to_player_in_room(&player_id, &room_id, Arc::new(ServerMessage::Pong))
                .await
                .expect("send through replacement room route"));
        } else {
            coordinator
                .send_to_player(&player_id, Arc::new(ServerMessage::Pong))
                .await
                .expect("send through replacement connection");
        }
        assert!(matches!(
            replacement_receiver.recv().await.as_deref(),
            Some(ServerMessage::Pong)
        ));
    }
}

#[tokio::test]
async fn drain_canceled_conditional_delivery_is_not_a_drop_or_relay_stat_loss() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(30),
        Arc::clone(&metrics),
    ));
    let player_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0001);
    let connection_stats = metrics.register_connection_delivery_stats(player_id);

    let (sender, _receiver) = mpsc::channel(1);
    sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("pre-fill outbound queue");
    let (close, _close_listener) = ConnectionCloseSignal::channel();

    coordinator
        .register_local_client(
            player_id,
            None,
            ClientDeliveryHandle {
                sender: sender.into(),
                close,
            },
        )
        .await
        .expect("register test client");

    let (drain_tx, drain_rx) = watch::channel(false);
    let send_task = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            let should_send = || true;
            coordinator
                .send_to_player_if(
                    &player_id,
                    Arc::new(ServerMessage::Pong),
                    &should_send,
                    drain_rx,
                )
                .await
        })
    };

    wait_for_counter(
        "conditional send reached the full-queue wait",
        10_000,
        || {
            metrics.websocket_delivery_attempts.load(Ordering::Relaxed) == 1
                && metrics
                    .websocket_backpressure_events
                    .load(Ordering::Relaxed)
                    == 1
        },
    )
    .await;

    drain_tx.send(true).expect("start shutdown drain");
    let delivered = tokio::time::timeout(Duration::from_secs(1), send_task)
        .await
        .expect("conditional send should wake when drain starts")
        .expect("conditional send task should not panic")
        .expect("conditional send should not error");

    assert!(
        !delivered,
        "drain-canceled conditional send must report no delivery"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        1,
        "drain cancellation should resolve the delivery attempt as canceled"
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        0,
        "canceled conditional delivery is not a dropped message"
    );
    assert_eq!(
        connection_stats.dropped_for_you.load(Ordering::Relaxed),
        0,
        "RelayStats dropped_for_you must only count true per-connection loss"
    );
    assert_eq!(
        connection_stats.sent_to_you.load(Ordering::Relaxed),
        0,
        "the canceled message was never enqueued"
    );
    assert_eq!(
        connection_stats.backpressure_events.load(Ordering::Relaxed),
        1,
        "the attempt did wait on the recipient's full outbound queue"
    );
}

/// A drain that flips while an initial transition is parked on its reserved
/// frame must resolve the attempt as canceled — the same outcome the
/// conditional-delivery park records — instead of the parked-wait guard's
/// generic dropped-message accounting. Red condition: the flip dropped the
/// parked reservation, counting `messages_dropped` and leaving
/// `deliveries_canceled` untouched.
#[tokio::test(start_paused = true)]
async fn drain_flip_during_initial_transition_park_cancels_instead_of_dropping() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(30),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0A10);
    let player_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0A11);

    let (sender, mut receiver) = mpsc::channel(1);
    let capacity_probe = sender.clone();
    sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("fill the one-slot transition queue");
    let (close, close_listener) = ConnectionCloseSignal::channel();
    let delivery = ClientDeliveryHandle::new(sender, close);

    let (drain_tx, drain_rx) = watch::channel(false);
    let registration = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            coordinator
                .register_local_client_with_initial_message_async(
                    player_id,
                    room_id,
                    delivery,
                    &|| true,
                    None,
                    Some(drain_rx),
                    Box::new(|_| Box::pin(async { Ok(Arc::new(ServerMessage::Pong)) })),
                )
                .await
        })
    };
    wait_for_counter("initial transition reached backpressure", 10_000, || {
        metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 1
    })
    .await;

    drain_tx.send(true).expect("start shutdown drain");
    let outcome = tokio::time::timeout(Duration::from_secs(1), registration)
        .await
        .expect("the drain flip must wake the parked transition")
        .expect("registration task should not panic")
        .expect("registration should not error");
    assert_eq!(outcome, DeliveryOutcome::Canceled);
    assert_eq!(
        close_listener.requested_reason(),
        None,
        "a drain cancellation is not the recipient's fault and requests no close"
    );
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        1,
        "the attempt was counted when the reservation parked"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        1,
        "the drain flip must resolve the attempt as canceled"
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        0,
        "a drain cancellation enqueued nothing and must not count as a dropped message"
    );
    receiver
        .recv()
        .await
        .expect("the pre-filled frame is still readable");
    let unexpected = receiver.try_recv();
    assert!(
        matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)),
        "no transition frame may be enqueued by a canceled registration"
    );
    // The parked reservation never held a permit; the dropped in-flight
    // reserve must likewise leave the queue fully usable.
    capacity_probe
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("capacity released after the canceled park");
}

/// A drain that flipped before the transition starts refuses without
/// counting an attempt: no reservation is taken, no ledger resolves, and no
/// baseline is enqueued.
#[tokio::test]
async fn pre_flipped_drain_refuses_the_initial_transition_before_counting() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(30),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0A18);
    let player_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0A19);

    let (sender, mut receiver) = mpsc::channel(1);
    // Keep the channel open past the refused call so the emptiness assert
    // below observes `Empty`, not the test plumbing's `Disconnected`.
    let _channel_liveness_probe = sender.clone();
    let delivery = ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached());
    let (drain_tx, drain_rx) = watch::channel(true);

    let outcome = coordinator
        .register_local_client_with_initial_message_async(
            player_id,
            room_id,
            delivery,
            &|| true,
            None,
            Some(drain_rx),
            Box::new(|_| Box::pin(async { Ok(Arc::new(ServerMessage::Pong)) })),
        )
        .await
        .expect("a pre-flipped drain refusal is not an error");
    let _keep_drain_sender_alive = drain_tx;

    assert_eq!(outcome, DeliveryOutcome::Canceled);
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        0,
        "a refusal before the attempt starts must not count an attempt"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        0,
        "no attempt means no outcome to resolve"
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        0,
        "a pre-attempt refusal drops nothing"
    );
    let unexpected = receiver.try_recv();
    assert!(
        matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)),
        "a pre-attempt refusal must not enqueue its baseline"
    );
}

/// A drain-gated commit refusal happens after the transition reserved its
/// frame, so the released reservation must be accounted as a canceled
/// delivery attempt. Red condition: the refusal returned `Canceled` without
/// resolving the attempt, leaving `deliveries_canceled` untouched.
#[tokio::test]
async fn drain_gated_commit_refusal_accounts_the_reserved_baseline() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(30),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0A12);
    let player_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0A13);

    let (sender, mut receiver) = mpsc::channel(1);
    let capacity_probe = sender.clone();
    let delivery = ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached());
    let commit_gate = std::sync::Mutex::new(());
    let (drain_tx, drain_rx) = watch::channel(false);

    let outcome = coordinator
        .register_local_client_with_initial_message_async(
            player_id,
            room_id,
            delivery,
            &|| false,
            Some(&commit_gate),
            Some(drain_rx),
            Box::new(|_| Box::pin(async { Ok(Arc::new(ServerMessage::Pong)) })),
        )
        .await
        .expect("a gate refusal is not an error");

    assert_eq!(outcome, DeliveryOutcome::Canceled);
    let _keep_drain_sender_alive = drain_tx;
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        1,
        "the attempt was counted when the reservation succeeded"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        1,
        "the gate refusal must resolve the attempt as canceled"
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        0,
        "a gate refusal enqueued nothing and must not count as a dropped message"
    );
    let unexpected = receiver.try_recv();
    assert!(
        matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)),
        "a refused transition must not enqueue its baseline"
    );
    capacity_probe
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("the refused reservation released its capacity slot");
}

/// A physical close pinned by the baseline builder must cancel registration
/// before the reserved baseline and room route commit.
#[tokio::test]
async fn test_initial_registration_close_before_commit_cancels_baseline_and_route() {
    for kind in [ControlQueueKind::Legacy, ControlQueueKind::Classified] {
        for async_builder in [false, true] {
            for close_before_commit in [false, true] {
                let context = format!(
                    "{kind:?}, async={async_builder}, close_before_commit={close_before_commit}"
                );
                let metrics = Arc::new(ServerMetrics::new());
                let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
                    Duration::from_secs(30),
                    Arc::clone(&metrics),
                );
                let room_id = RoomId::new_v4();
                let player_id = PlayerId::new_v4();
                let (delivery, _listener, mut receiver) = full_control_queue(kind);
                receiver.pop_message("release the initial registration slot");
                let capacity_probe = delivery.sender.clone();
                let close = delivery.close.clone();
                let builder_close = close.clone();
                let build = move || {
                    // Both builders run after the queue reservation succeeds.
                    if close_before_commit {
                        assert!(builder_close.request_close(CloseReason::Unregistered));
                    }
                    Arc::new(ServerMessage::Pong)
                };
                let outcome = if async_builder {
                    coordinator
                        .register_local_client_with_initial_message_async(
                            player_id,
                            room_id,
                            delivery,
                            &|| true,
                            None,
                            None,
                            Box::new(move |_| Box::pin(async move { Ok(build()) })),
                        )
                        .await
                } else {
                    coordinator
                        .register_local_client_with_initial_message(
                            player_id,
                            room_id,
                            delivery,
                            Box::new(build),
                        )
                        .await
                }
                .expect("registration resolves without a storage error");

                assert_eq!(
                    outcome,
                    if close_before_commit {
                        DeliveryOutcome::Canceled
                    } else {
                        DeliveryOutcome::Delivered
                    },
                    "{context}"
                );
                let routes = coordinator
                    .routed_player_ids(&room_id)
                    .await
                    .expect("inspect registration routes")
                    .expect("in-memory coordinator exposes routes");
                if close_before_commit {
                    assert!(routes.is_empty(), "{context}: no route may commit");
                } else {
                    // A close after commit cannot revoke its delivered result.
                    assert!(close.request_close(CloseReason::Unregistered));
                    assert_eq!(routes, vec![player_id], "{context}");
                    assert!(matches!(
                        receiver
                            .pop_message("committed baseline survives later close")
                            .as_ref(),
                        ServerMessage::Pong
                    ));
                }
                receiver.assert_empty(&context);
                drop(
                    capacity_probe
                        .try_reserve_control(None)
                        .expect("registration releases its reserved queue slot"),
                );
                assert_eq!(
                    metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
                    1,
                    "{context}: exactly one delivery attempt"
                );
                assert_eq!(
                    metrics
                        .websocket_deliveries_canceled
                        .load(Ordering::Relaxed),
                    u64::from(close_before_commit),
                    "{context}: only a pre-commit close cancels the attempt"
                );
                assert_eq!(
                    metrics.websocket_messages_dropped.load(Ordering::Relaxed),
                    0,
                    "{context}: a canceled registration is not message loss"
                );
            }
        }
    }
}

/// A failed baseline build releases the reserved frame after the attempt was
/// counted, so the release must be accounted as a canceled delivery attempt.
/// Red condition: the error propagated without resolving the attempt.
#[tokio::test]
async fn failed_baseline_builder_accounts_the_reserved_transition() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(30),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0A14);
    let player_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0A15);

    let (sender, mut receiver) = mpsc::channel(1);
    let capacity_probe = sender.clone();
    let delivery = ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached());

    let error = coordinator
        .register_local_client_with_initial_message_async(
            player_id,
            room_id,
            delivery,
            &|| true,
            None,
            None,
            Box::new(|_| {
                Box::pin(async { Err(anyhow::anyhow!("sentinel baseline build failure")) })
            }),
        )
        .await
        .expect_err("the builder failure must propagate");
    assert!(
        error
            .to_string()
            .contains("sentinel baseline build failure"),
        "the propagated error must be the builder's: {error}"
    );
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        1,
        "the attempt was counted when the reservation succeeded"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        1,
        "the failed build must resolve the attempt as canceled"
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        0,
        "a failed build enqueued nothing and must not count as a dropped message"
    );
    let unexpected = receiver.try_recv();
    assert!(
        matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)),
        "a failed build must not enqueue its baseline"
    );
    capacity_probe
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("the failed build released its capacity slot");
}

/// Dropping the registration future while its builder is parked — an external
/// cancellation between the reservation and the commit — releases the
/// reserved frame through the guard's cancellation accounting. Red condition:
/// the drop released the permit silently, leaving the attempt unresolved.
#[tokio::test]
async fn dropped_registration_between_reservation_and_commit_accounts_the_attempt() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(30),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0A1A);
    let player_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0A1B);

    let (sender, mut receiver) = mpsc::channel(1);
    let capacity_probe = sender.clone();
    let delivery = ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached());

    let mut registration = Box::pin(
        coordinator.register_local_client_with_initial_message_async(
            player_id,
            room_id,
            delivery,
            &|| true,
            None,
            None,
            Box::new(|_| Box::pin(std::future::pending::<anyhow::Result<Arc<ServerMessage>>>())),
        ),
    );
    // One poll reserves the permit on the empty queue and parks inside the
    // never-resolving builder.
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    assert!(
        std::future::Future::poll(registration.as_mut(), &mut cx).is_pending(),
        "the parked builder must hold the registration open"
    );
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        1,
        "the attempt was counted when the reservation succeeded"
    );

    drop(registration);
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        1,
        "dropping the parked registration must resolve the attempt as canceled"
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        0,
        "a dropped registration enqueued nothing and must not count as a dropped message"
    );
    let unexpected = receiver.try_recv();
    assert!(
        matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)),
        "a dropped registration must not enqueue its baseline"
    );
    capacity_probe
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("the dropped registration released its capacity slot");
}

/// The committed path defuses the reservation guard, so a successful
/// transition resolves its attempt exactly once: the enqueued baseline is
/// delivered and no cancellation is counted.
#[tokio::test]
async fn committed_initial_transition_resolves_its_attempt_exactly_once() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(30),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0A16);
    let player_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0A17);

    let (sender, mut receiver) = mpsc::channel(4);
    let delivery = ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached());
    let commit_gate = std::sync::Mutex::new(());
    let (drain_tx, drain_rx) = watch::channel(false);

    let outcome = coordinator
        .register_local_client_with_initial_message_async(
            player_id,
            room_id,
            delivery,
            &|| true,
            Some(&commit_gate),
            Some(drain_rx),
            Box::new(|_| Box::pin(async { Ok(Arc::new(ServerMessage::Pong)) })),
        )
        .await
        .expect("a committed transition is not an error");
    let _keep_drain_sender_alive = drain_tx;

    assert_eq!(outcome, DeliveryOutcome::Delivered);
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        1,
        "the attempt was counted exactly once"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        0,
        "a committed transition must not also count as canceled"
    );
    let delivered = receiver.try_recv();
    assert!(
        matches!(delivered.as_deref(), Ok(ServerMessage::Pong)),
        "the committed transition must deliver its baseline exactly once"
    );
}

#[tokio::test]
async fn slow_consumer_retry_cancels_already_reserved_broadcast_permits() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_millis(1),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0100);
    let sender_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0101);
    let healthy_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0102);
    let slow_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0103);

    let (healthy_sender, mut healthy_receiver) = mpsc::channel(1);
    let (healthy_close, _healthy_close_listener) = ConnectionCloseSignal::channel();
    coordinator
        .register_local_client(
            healthy_id,
            Some(room_id),
            ClientDeliveryHandle {
                sender: healthy_sender.into(),
                close: healthy_close,
            },
        )
        .await
        .expect("register healthy recipient");

    let (slow_sender, slow_receiver) = mpsc::channel(1);
    slow_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("pre-fill slow recipient queue");
    let (slow_close, _slow_close_listener) = ConnectionCloseSignal::channel();
    coordinator
        .register_local_client(
            slow_id,
            Some(room_id),
            ClientDeliveryHandle {
                sender: slow_sender.into(),
                close: slow_close,
            },
        )
        .await
        .expect("register slow recipient");

    let (drain_tx, drain_rx) = watch::channel(false);
    let should_send = || true;
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let before_send = {
        let hook_calls = Arc::clone(&hook_calls);
        Box::new(move || {
            let hook_calls = Arc::clone(&hook_calls);
            Box::pin(async move {
                hook_calls.fetch_add(1, Ordering::Relaxed);
            }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        })
    };

    let delivered = coordinator
        .broadcast_to_room_except_if_with_hook(
            &room_id,
            &sender_id,
            Arc::new(ServerMessage::Pong),
            &should_send,
            drain_rx,
            before_send,
        )
        .await
        .expect("broadcast succeeds");

    assert!(
        delivered,
        "broadcast should retry after pruning the slow recipient and reach the healthy recipient"
    );
    assert_eq!(
        hook_calls.load(Ordering::Relaxed),
        1,
        "replay hook must only run for the committed retry"
    );
    let delivered_message = tokio::time::timeout(Duration::from_secs(1), healthy_receiver.recv())
        .await
        .expect("healthy recipient should receive committed retry")
        .expect("healthy recipient channel remains open");
    assert!(
        matches!(*delivered_message, ServerMessage::Pong),
        "healthy recipient should receive the broadcast payload"
    );

    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        3,
        "first pass reserves healthy and drops slow; retry reserves healthy again"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_enqueued
            .load(Ordering::Relaxed),
        1,
        "only the committed retry is enqueued"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        1,
        "healthy first-pass reservation must be canceled before the retry"
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        1,
        "slow recipient's timed-out first-pass message is the only true drop"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_channel_closed
            .load(Ordering::Relaxed),
        0,
        "no recipient channel closed during this scenario"
    );
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        metrics
            .websocket_deliveries_enqueued
            .load(Ordering::Relaxed)
            + metrics
                .websocket_deliveries_canceled
                .load(Ordering::Relaxed)
            + metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        "each attempted delivery should resolve as enqueued, canceled, or dropped"
    );

    drop(drain_tx);
    drop(slow_receiver);
}

#[tokio::test]
async fn rerouted_recipient_retries_broadcast_for_stable_peer_before_replay_hook() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(30),
        Arc::clone(&metrics),
    ));
    let room_a = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0200);
    let room_b = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0201);
    let source = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0202);
    let stable = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0203);
    let rerouted = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0204);

    let (stable_sender, mut stable_receiver) = mpsc::channel(2);
    coordinator
        .register_local_client(
            stable,
            Some(room_a),
            ClientDeliveryHandle::new(stable_sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("register stable recipient");

    let (queue_sender, _queue_receiver) = crate::coordination::outbound_queue::channel(1, 2);
    let stale_delivery =
        ClientDeliveryHandle::classified(queue_sender, ConnectionCloseSignal::detached());
    let mut current_delivery = stale_delivery.clone();
    current_delivery.sender = current_delivery.sender.next_generation();
    current_delivery
        .sender
        .try_send(Arc::new(ServerMessage::RoomLeft), None)
        .expect("advance the physical queue to the replacement generation");
    coordinator
        .register_local_client(rerouted, Some(room_a), stale_delivery)
        .await
        .expect("register stale routing snapshot");

    let hook_calls = Arc::new(AtomicUsize::new(0));
    let broadcast_task = {
        let coordinator = Arc::clone(&coordinator);
        let hook_calls = Arc::clone(&hook_calls);
        tokio::spawn(async move {
            let (_drain_tx, drain_rx) = watch::channel(false);
            let should_send = || true;
            coordinator
                .broadcast_to_room_except_if_with_hook(
                    &room_a,
                    &source,
                    Arc::new(ServerMessage::Pong),
                    &should_send,
                    drain_rx,
                    Box::new(move || {
                        Box::pin(async move {
                            hook_calls.fetch_add(1, Ordering::Relaxed);
                        })
                    }),
                )
                .await
        })
    };

    wait_for_counter(
        "stale recipient canceled the first snapshot",
        10_000,
        || {
            metrics
                .websocket_deliveries_canceled
                .load(Ordering::Relaxed)
                >= 2
        },
    )
    .await;
    coordinator
        .register_local_client(rerouted, Some(room_b), current_delivery)
        .await
        .expect("reroute replacement generation");

    assert!(
        tokio::time::timeout(Duration::from_secs(1), broadcast_task)
            .await
            .expect("broadcast retry should finish")
            .expect("broadcast task should not panic")
            .expect("broadcast retry should not error"),
        "the stable peer must receive the retried room event"
    );
    assert_eq!(
        hook_calls.load(Ordering::Relaxed),
        1,
        "replay records only the committed recipient snapshot"
    );
    assert!(matches!(
        stable_receiver.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    let unexpected = stable_receiver.try_recv();
    assert!(matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)));
}

#[tokio::test(start_paused = true)]
async fn replay_hook_and_live_broadcast_are_atomic_against_reconnect_registration() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0300);
    let existing = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0301);
    let reconnecting = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0302);
    let departed = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0303);

    let (existing_sender, mut existing_receiver) = mpsc::channel(4);
    coordinator
        .register_local_client(
            existing,
            Some(room_id),
            ClientDeliveryHandle::new(existing_sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("register existing room member");

    let replay_recorded = Arc::new(AtomicBool::new(false));
    let hook_entered = Arc::new(Notify::new());
    let release_hook = Arc::new(Notify::new());
    let broadcast_task = {
        let coordinator = Arc::clone(&coordinator);
        let replay_recorded = Arc::clone(&replay_recorded);
        let hook_entered = Arc::clone(&hook_entered);
        let release_hook = Arc::clone(&release_hook);
        tokio::spawn(async move {
            coordinator
                .broadcast_to_room_with_hook(
                    &room_id,
                    Arc::new(ServerMessage::PlayerLeft {
                        player_id: departed,
                        epoch: None,
                        final_seq: None,
                    }),
                    Box::new(move || {
                        Box::pin(async move {
                            replay_recorded.store(true, Ordering::Release);
                            hook_entered.notify_one();
                            release_hook.notified().await;
                        })
                    }),
                )
                .await
        })
    };
    hook_entered.notified().await;

    let room_b = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0304);
    let player_b = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0305);
    let (sender_b, mut receiver_b) = mpsc::channel(2);
    let mut room_b_registration = Box::pin(coordinator.register_local_client(
        player_b,
        Some(room_b),
        ClientDeliveryHandle::new(sender_b, ConnectionCloseSignal::detached()),
    ));
    match futures_util::poll!(room_b_registration.as_mut()) {
        std::task::Poll::Ready(result) => {
            result.expect("room-B registration must ignore room-A replay hook")
        }
        std::task::Poll::Pending => {
            panic!("room-A replay hook blocked unrelated room-B routing")
        }
    }
    coordinator
        .broadcast_to_room(&room_b, Arc::new(ServerMessage::Pong))
        .await
        .expect("room-B broadcast remains independent from room-A replay hook");
    let room_b_message = receiver_b
        .try_recv()
        .expect("room-B broadcast completes before room-A hook release");
    assert!(matches!(room_b_message.as_ref(), ServerMessage::Pong));

    let (reconnecting_sender, mut reconnecting_receiver) = mpsc::channel(4);
    let mut registration_task = {
        let coordinator = Arc::clone(&coordinator);
        let replay_recorded = Arc::clone(&replay_recorded);
        tokio::spawn(async move {
            coordinator
                .register_local_client_with_initial_message_async(
                    reconnecting,
                    room_id,
                    ClientDeliveryHandle::new(
                        reconnecting_sender,
                        ConnectionCloseSignal::detached(),
                    ),
                    &|| true,
                    None,
                    None,
                    Box::new(move |_| {
                        Box::pin(async move {
                            Ok(Arc::new(ServerMessage::Error {
                                message: if replay_recorded.load(Ordering::Acquire) {
                                    "replay contains PlayerLeft".to_string()
                                } else {
                                    "replay missed PlayerLeft".to_string()
                                },
                                error_code: None,
                            }))
                        })
                    }),
                )
                .await
        })
    };

    assert!(
        tokio::time::timeout(Duration::from_millis(1), &mut registration_task)
            .await
            .is_err(),
        "reconnect registration must wait while replay and live delivery share the routing snapshot"
    );
    release_hook.notify_one();

    assert!(broadcast_task
        .await
        .expect("broadcast task should not panic")
        .expect("broadcast should succeed"));
    assert_eq!(
        registration_task
            .await
            .expect("registration task should not panic")
            .expect("registration should succeed"),
        crate::coordination::DeliveryOutcome::Delivered
    );

    assert!(matches!(
        existing_receiver.recv().await.as_deref(),
        Some(ServerMessage::PlayerLeft { player_id, .. }) if *player_id == departed
    ));
    match reconnecting_receiver
        .recv()
        .await
        .expect("reconnector receives its baseline")
        .as_ref()
    {
        ServerMessage::Error { message, .. } => {
            assert_eq!(message, "replay contains PlayerLeft");
        }
        other => panic!("unexpected reconnect baseline marker: {other:?}"),
    }
    let unexpected = reconnecting_receiver.try_recv();
    assert!(
        matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)),
        "the reconnector must not receive PlayerLeft live as well as through replay"
    );
}

fn two_frame_batch(player_id: PlayerId) -> RoomRecipientMessages {
    RoomRecipientMessages {
        player_id,
        first_phase: 0,
        messages: vec![
            Arc::new(ServerMessage::Pong),
            Arc::new(ServerMessage::Error {
                message: "tailored plan marker".to_string(),
                error_code: None,
            }),
        ],
    }
}

async fn classified_room_member(
    room_id: RoomId,
    player_id: PlayerId,
) -> (
    ClientDeliveryHandle,
    DeliverySender,
    DeliverySender,
    crate::coordination::outbound_queue::OutboundReceiver,
) {
    let (sender, mut receiver) = crate::coordination::outbound_queue::channel(1, 2);
    let outside_room = DeliverySender::classified(sender);
    outside_room.set_protocol_version(3);
    let in_room = outside_room.next_generation();
    in_room
        .try_send(
            Arc::new(ServerMessage::SpectatorJoined(Box::new(
                SpectatorJoinedPayload {
                    room_id,
                    room_code: "transaction-room".to_string(),
                    spectator_id: player_id,
                    game_name: "transaction-room".to_string(),
                    current_players: Vec::new(),
                    current_spectators: Vec::new(),
                    lobby_state: LobbyState::Lobby,
                    reason: None,
                },
            ))),
            Some(room_id),
        )
        .expect("establish the classified transaction room generation");
    receiver
        .recv()
        .await
        .expect("classified transaction receiver remains accountable")
        .expect("room-generation transition must be queued");
    let next_generation = in_room.next_generation();
    let handle = ClientDeliveryHandle {
        sender: in_room.clone(),
        close: ConnectionCloseSignal::detached(),
    };
    (handle, in_room, next_generation, receiver)
}

#[tokio::test]
async fn two_frame_transaction_progresses_at_minimum_control_capacity() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0428);
    let player = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0429);
    let (sender, mut receiver) = mpsc::channel(2);
    sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("occupy one of the minimum two control slots");
    coordinator
        .register_local_client(
            player,
            Some(room_id),
            ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("register minimum-capacity recipient");
    let transaction = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            coordinator
                .commit_room_messages_if_members_with_hook(
                    &room_id,
                    &[player],
                    vec![two_frame_batch(player)],
                    vec![],
                    Box::new(|| Box::pin(async { Ok(true) })),
                    Box::new(|_| true),
                )
                .await
        })
    };
    wait_for_counter("second reservation reached backpressure", 10_000, || {
        metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 1
    })
    .await;
    assert!(matches!(
        receiver.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    assert_eq!(
        transaction
            .await
            .expect("transaction task must not panic")
            .expect("minimum-capacity transaction succeeds"),
        RoomMessageTransactionOutcome::Committed
    );
    assert!(matches!(
        receiver.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    assert!(matches!(
        receiver.recv().await.as_deref(),
        Some(ServerMessage::Error { message, .. }) if message == "tailored plan marker"
    ));
}

#[tokio::test]
async fn paused_room_transaction_does_not_block_other_room_registration() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let room_a = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0470);
    let room_b = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0471);
    let player_a = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0472);
    let player_b = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0473);
    let (sender_a, _receiver_a) = mpsc::channel(2);
    coordinator
        .register_local_client(
            player_a,
            Some(room_a),
            ClientDeliveryHandle::new(sender_a, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("register room-A transaction member");

    let hook_entered = Arc::new(Notify::new());
    let release_hook = Arc::new(Notify::new());
    let transaction = {
        let coordinator = Arc::clone(&coordinator);
        let hook_entered = Arc::clone(&hook_entered);
        let release_hook = Arc::clone(&release_hook);
        tokio::spawn(async move {
            coordinator
                .commit_room_messages_if_members_with_hook(
                    &room_a,
                    &[player_a],
                    vec![RoomRecipientMessages::in_order(
                        player_a,
                        vec![Arc::new(ServerMessage::Pong)],
                    )],
                    vec![],
                    Box::new(move || {
                        Box::pin(async move {
                            hook_entered.notify_one();
                            release_hook.notified().await;
                            Ok(true)
                        })
                    }),
                    Box::new(|_| true),
                )
                .await
        })
    };
    hook_entered.notified().await;

    let (sender_b, mut receiver_b) = mpsc::channel(2);
    let mut room_b_registration = Box::pin(coordinator.register_local_client(
        player_b,
        Some(room_b),
        ClientDeliveryHandle::new(sender_b, ConnectionCloseSignal::detached()),
    ));
    match futures_util::poll!(room_b_registration.as_mut()) {
        std::task::Poll::Ready(result) => {
            result.expect("room-B registration must remain independent")
        }
        std::task::Poll::Pending => {
            panic!("a paused room-A transaction blocked unrelated room-B routing")
        }
    }

    coordinator
        .broadcast_to_room(&room_b, Arc::new(ServerMessage::Pong))
        .await
        .expect("room-B relay must remain independent");
    let room_b_message = receiver_b
        .try_recv()
        .expect("room-B relay must complete before room-A hook release");
    assert!(matches!(room_b_message.as_ref(), ServerMessage::Pong));

    let same_room_joiner = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0474);
    let (same_room_sender, _same_room_receiver) = mpsc::channel(2);
    let mut same_room_registration = Box::pin(coordinator.register_local_client(
        same_room_joiner,
        Some(room_a),
        ClientDeliveryHandle::new(same_room_sender, ConnectionCloseSignal::detached()),
    ));
    assert!(
        futures_util::poll!(same_room_registration.as_mut()).is_pending(),
        "room-A routing must remain frozen through its durable hook"
    );

    release_hook.notify_one();
    assert_eq!(
        transaction
            .await
            .expect("room-A transaction task must not panic")
            .expect("room-A transaction must succeed"),
        RoomMessageTransactionOutcome::Committed
    );
    same_room_registration
        .await
        .expect("same-room routing resumes after transaction commit");
}

#[tokio::test]
async fn classified_two_frame_transaction_progresses_at_minimum_control_capacity() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_042A);
    let player = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_042B);
    let (handle, room_sender, _, mut receiver) = classified_room_member(room_id, player).await;
    room_sender
        .try_send(Arc::new(ServerMessage::Pong), Some(room_id))
        .expect("occupy one of the minimum two classified control slots");
    coordinator
        .register_local_client(player, Some(room_id), handle)
        .await
        .expect("register classified minimum-capacity recipient");

    let transaction = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            coordinator
                .commit_room_messages_if_members_with_hook(
                    &room_id,
                    &[player],
                    vec![two_frame_batch(player)],
                    vec![],
                    Box::new(|| Box::pin(async { Ok(true) })),
                    Box::new(|failed_phase_zero| {
                        assert_eq!(failed_phase_zero, 0);
                        true
                    }),
                )
                .await
        })
    };
    wait_for_counter(
        "second classified reservation reached backpressure",
        10_000,
        || {
            metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed)
                == 1
        },
    )
    .await;
    assert!(matches!(
        receiver
            .recv()
            .await
            .expect("classified queue remains accountable")
            .expect("occupied control must be queued")
            .payload,
        crate::coordination::outbound_queue::OutboundPayload::Message(message)
            if matches!(message.as_ref(), ServerMessage::Pong)
    ));

    assert_eq!(
        transaction
            .await
            .expect("classified transaction task must not panic")
            .expect("minimum-capacity classified transaction succeeds"),
        RoomMessageTransactionOutcome::Committed
    );
    for expected_phase in ["phase zero", "phase one"] {
        let queued = receiver
            .recv()
            .await
            .expect("classified queue remains accountable")
            .unwrap_or_else(|| panic!("{expected_phase} must be queued"));
        match (expected_phase, queued.payload) {
            (
                "phase zero",
                crate::coordination::outbound_queue::OutboundPayload::Message(message),
            ) => assert!(matches!(message.as_ref(), ServerMessage::Pong)),
            (
                "phase one",
                crate::coordination::outbound_queue::OutboundPayload::Message(message),
            ) => assert!(matches!(
                message.as_ref(),
                ServerMessage::Error { message, .. } if message == "tailored plan marker"
            )),
            (_, payload) => panic!("unexpected {expected_phase} payload: {payload:?}"),
        }
    }

    room_sender
        .try_send(Arc::new(ServerMessage::Pong), Some(room_id))
        .expect("committed permits must leave classified capacity reusable");
    assert!(receiver
        .recv()
        .await
        .expect("classified queue remains accountable")
        .is_some());
    coordinator
        .unregister_local_client(&player)
        .await
        .expect("remove the classified transaction route");
    drop(room_sender);
    assert!(receiver
        .recv()
        .await
        .expect("classified queue remains accountable")
        .is_none());
}

#[tokio::test]
async fn synthetic_classified_scope_change_during_hook_reports_exact_phase_failure() {
    for continue_publication in [true, false] {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(1),
            Arc::clone(&metrics),
        );
        let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0460);
        let actor = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0461);
        let incumbent = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0462);
        let (actor_handle, _actor_room_sender, actor_transition, mut actor_receiver) =
            classified_room_member(room_id, actor).await;
        let (
            incumbent_handle,
            incumbent_room_sender,
            _incumbent_transition,
            mut incumbent_receiver,
        ) = classified_room_member(room_id, incumbent).await;
        coordinator
            .register_local_client(actor, Some(room_id), actor_handle)
            .await
            .expect("register classified phase-zero actor");
        coordinator
            .register_local_client(incumbent, Some(room_id), incumbent_handle)
            .await
            .expect("register classified phase-one incumbent");
        let callback_calls = Arc::new(AtomicUsize::new(0));
        let callback_failures = Arc::new(AtomicUsize::new(usize::MAX));
        let observed_calls = Arc::clone(&callback_calls);
        let observed_failures = Arc::clone(&callback_failures);

        let outcome = coordinator
            .commit_room_messages_if_members_with_hook(
                &room_id,
                &[actor, incumbent],
                vec![
                    RoomRecipientMessages::in_order(actor, vec![Arc::new(ServerMessage::Pong)]),
                    RoomRecipientMessages::from_first_phase(
                        incumbent,
                        1,
                        vec![Arc::new(ServerMessage::Pong)],
                    ),
                ],
                vec![],
                Box::new(move || {
                    Box::pin(async move {
                        actor_transition
                            .try_send(Arc::new(ServerMessage::RoomLeft), None)
                            .expect("synthetically invalidate held actor permit scope");
                        Ok(true)
                    })
                }),
                Box::new(move |failed_phase_zero| {
                    observed_calls.fetch_add(1, Ordering::AcqRel);
                    observed_failures.store(failed_phase_zero, Ordering::Release);
                    continue_publication
                }),
            )
            .await
            .expect("synthetic post-hook scope change is a degraded delivery outcome");

        let expected_failed_frames = if continue_publication { 1 } else { 2 };
        assert_eq!(
            outcome,
            RoomMessageTransactionOutcome::CommittedDegraded {
                failed_frames: expected_failed_frames,
            },
            "continue_publication={continue_publication}"
        );
        assert_eq!(callback_calls.load(Ordering::Acquire), 1);
        assert_eq!(callback_failures.load(Ordering::Acquire), 1);
        assert_eq!(
            metrics
                .websocket_deliveries_canceled
                .load(Ordering::Relaxed),
            expected_failed_frames as u64,
            "every stale or dependency-canceled permit must be counted exactly"
        );
        assert!(matches!(
            actor_receiver
                .recv()
                .await
                .expect("actor queue remains accountable")
                .expect("actor transition must be queued")
                .payload,
            crate::coordination::outbound_queue::OutboundPayload::Message(message)
                if matches!(message.as_ref(), ServerMessage::RoomLeft)
        ));
        let unexpected_actor_frame = actor_receiver.try_recv();
        assert!(matches!(
            unexpected_actor_frame,
            Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
        ));
        if continue_publication {
            assert!(matches!(
                incumbent_receiver
                    .recv()
                    .await
                    .expect("incumbent queue remains accountable")
                    .expect("independent phase one must be queued")
                    .payload,
                crate::coordination::outbound_queue::OutboundPayload::Message(message)
                    if matches!(message.as_ref(), ServerMessage::Pong)
            ));
        } else {
            let unexpected_incumbent_frame = incumbent_receiver.try_recv();
            assert!(matches!(
                unexpected_incumbent_frame,
                Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
            ));
        }
        incumbent_room_sender
            .try_send(Arc::new(ServerMessage::Pong), Some(room_id))
            .expect("committed or canceled phase-one permit must release its slot");
        assert!(incumbent_receiver
            .recv()
            .await
            .expect("incumbent queue remains accountable")
            .is_some());
    }
}

#[tokio::test]
async fn classified_generation_replacement_before_hook_aborts_without_partial_frames() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0470);
    let player = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0471);
    let (handle, room_sender, replacement_sender, mut receiver) =
        classified_room_member(room_id, player).await;
    room_sender
        .try_send(Arc::new(ServerMessage::Pong), Some(room_id))
        .expect("occupy one slot so the second reservation waits");
    coordinator
        .register_local_client(player, Some(room_id), handle)
        .await
        .expect("register the original classified generation");
    let hook_called = Arc::new(AtomicBool::new(false));
    let transaction = {
        let coordinator = Arc::clone(&coordinator);
        let hook_called = Arc::clone(&hook_called);
        tokio::spawn(async move {
            coordinator
                .commit_room_messages_if_members_with_hook(
                    &room_id,
                    &[player],
                    vec![two_frame_batch(player)],
                    vec![],
                    Box::new(move || {
                        Box::pin(async move {
                            hook_called.store(true, Ordering::Release);
                            Ok(true)
                        })
                    }),
                    Box::new(|_| true),
                )
                .await
        })
    };
    wait_for_counter("second classified reservation is waiting", 10_000, || {
        metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 1
    })
    .await;

    let mut clients = coordinator.local_clients.write().await;
    assert!(receiver
        .recv()
        .await
        .expect("classified queue remains accountable")
        .is_some());
    clients.insert(
        player,
        ClientDeliveryHandle {
            sender: replacement_sender.clone(),
            close: ConnectionCloseSignal::detached(),
        },
    );
    drop(clients);

    assert_eq!(
        transaction
            .await
            .expect("generation-replacement task must not panic")
            .expect("routing change is not an infrastructure failure"),
        RoomMessageTransactionOutcome::RoutingChanged
    );
    assert!(!hook_called.load(Ordering::Acquire));
    let unexpected_frame = receiver.try_recv();
    assert!(matches!(
        unexpected_frame,
        Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
    ));
    replacement_sender
        .try_send(Arc::new(ServerMessage::RoomLeft), None)
        .expect("aborted reservations must leave capacity for the replacement generation");
    assert!(receiver
        .recv()
        .await
        .expect("classified queue remains accountable")
        .is_some());
}

#[tokio::test]
async fn classified_stale_reservation_retries_whole_transaction_before_hook() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0472);
    let actor = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0473);
    let incumbent = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0474);
    let (actor_handle, _actor_room_sender, actor_transition_sender, mut actor_receiver) =
        classified_room_member(room_id, actor).await;
    let (
        incumbent_handle,
        incumbent_room_sender,
        _incumbent_transition_sender,
        mut incumbent_receiver,
    ) = classified_room_member(room_id, incumbent).await;
    coordinator
        .register_local_client(actor, Some(room_id), actor_handle)
        .await
        .expect("register the original actor generation");
    coordinator
        .register_local_client(incumbent, Some(room_id), incumbent_handle)
        .await
        .expect("register the stable incumbent generation");

    let transition_permit = actor_transition_sender
        .try_reserve_control(None)
        .expect("pre-reserve the actor's next-generation transition slot");
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let callback_calls = Arc::new(AtomicUsize::new(0));
    let transaction = {
        let coordinator = Arc::clone(&coordinator);
        let hook_calls = Arc::clone(&hook_calls);
        let callback_calls = Arc::clone(&callback_calls);
        tokio::spawn(async move {
            coordinator
                .commit_room_messages_if_members_with_hook(
                    &room_id,
                    &[actor, incumbent],
                    vec![
                        two_frame_batch(actor),
                        RoomRecipientMessages::from_first_phase(
                            incumbent,
                            1,
                            vec![Arc::new(ServerMessage::Pong)],
                        ),
                    ],
                    vec![],
                    Box::new(move || {
                        Box::pin(async move {
                            hook_calls.fetch_add(1, Ordering::AcqRel);
                            Ok(true)
                        })
                    }),
                    Box::new(move |failed_phase_zero| {
                        assert_eq!(failed_phase_zero, 0);
                        callback_calls.fetch_add(1, Ordering::AcqRel);
                        true
                    }),
                )
                .await
        })
    };
    wait_for_counter(
        "the actor's second old-generation reservation is waiting",
        10_000,
        || {
            metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed)
                == 1
                && metrics.websocket_delivery_attempts.load(Ordering::Relaxed) >= 3
        },
    )
    .await;

    // Hold the route write lock across the queue transition so the retry can
    // only refresh after the matching delivery handle publishes generation 2.
    let mut clients = coordinator.local_clients.write().await;
    assert!(
        transition_permit
            .send(Arc::new(ServerMessage::SpectatorJoined(Box::new(
                SpectatorJoinedPayload {
                    room_id,
                    room_code: "transaction-retry".to_string(),
                    spectator_id: actor,
                    game_name: "transaction-retry".to_string(),
                    current_players: Vec::new(),
                    current_spectators: Vec::new(),
                    lobby_state: LobbyState::Lobby,
                    reason: None,
                },
            ))))
            .expect("commit the next-generation transition")
            .enqueued,
        "the transition must be queued"
    );
    clients.insert(
        actor,
        ClientDeliveryHandle {
            sender: actor_transition_sender.clone(),
            close: ConnectionCloseSignal::detached(),
        },
    );
    drop(clients);

    assert!(matches!(
        actor_receiver
            .recv()
            .await
            .expect("actor queue remains accountable")
            .expect("generation transition must be queued")
            .payload,
        crate::coordination::outbound_queue::OutboundPayload::Message(message)
            if matches!(message.as_ref(), ServerMessage::SpectatorJoined(_))
    ));
    let unexpected_incumbent_frame = incumbent_receiver.try_recv();
    assert!(matches!(
        unexpected_incumbent_frame,
        Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
    ));

    assert_eq!(
        transaction
            .await
            .expect("stale-reservation transaction task must not panic")
            .expect("stale reservation retry is not an infrastructure failure"),
        RoomMessageTransactionOutcome::Committed
    );
    assert_eq!(hook_calls.load(Ordering::Acquire), 1);
    assert_eq!(callback_calls.load(Ordering::Acquire), 1);
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        6,
        "the complete stale attempt and complete refreshed attempt must each reserve all three frames"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        3,
        "the stale actor attempt, its held permit, and the incumbent sibling permit must each be canceled exactly once"
    );
    for expected in ["phase zero", "phase one"] {
        let queued = actor_receiver
            .try_recv()
            .unwrap_or_else(|error| panic!("actor {expected} must be queued: {error:?}"));
        match (expected, queued.payload) {
            (
                "phase zero",
                crate::coordination::outbound_queue::OutboundPayload::Message(message),
            ) => assert!(matches!(message.as_ref(), ServerMessage::Pong)),
            (
                "phase one",
                crate::coordination::outbound_queue::OutboundPayload::Message(message),
            ) => assert!(matches!(
                message.as_ref(),
                ServerMessage::Error { message, .. } if message == "tailored plan marker"
            )),
            (_, payload) => panic!("unexpected actor {expected} payload: {payload:?}"),
        }
    }
    assert!(matches!(
        incumbent_receiver
            .try_recv()
            .expect("incumbent phase one must be queued")
            .payload,
        crate::coordination::outbound_queue::OutboundPayload::Message(message)
            if matches!(message.as_ref(), ServerMessage::Pong)
    ));

    for _ in 0..2 {
        actor_transition_sender
            .try_send(Arc::new(ServerMessage::Pong), Some(room_id))
            .expect("retried actor permits must leave both capacity slots reusable");
        incumbent_room_sender
            .try_send(Arc::new(ServerMessage::Pong), Some(room_id))
            .expect("retried incumbent permit must leave both capacity slots reusable");
    }
    for _ in 0..2 {
        for (receiver, member) in [
            (&mut actor_receiver, "actor"),
            (&mut incumbent_receiver, "incumbent"),
        ] {
            assert!(matches!(
                receiver
                    .try_recv()
                    .unwrap_or_else(|error| panic!("{member} capacity probe: {error:?}"))
                    .payload,
                crate::coordination::outbound_queue::OutboundPayload::Message(message)
                    if matches!(message.as_ref(), ServerMessage::Pong)
            ));
        }
    }
}

#[tokio::test]
async fn classified_hook_rejection_and_error_release_every_reservation() {
    for hook_errors in [false, true] {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(1),
            Arc::clone(&metrics),
        );
        let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0480);
        let alice = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0481);
        let bob = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0482);
        let (alice_handle, alice_sender, _alice_next, mut alice_receiver) =
            classified_room_member(room_id, alice).await;
        let (bob_handle, bob_sender, _bob_next, mut bob_receiver) =
            classified_room_member(room_id, bob).await;
        coordinator
            .register_local_client(alice, Some(room_id), alice_handle)
            .await
            .expect("register classified Alice");
        coordinator
            .register_local_client(bob, Some(room_id), bob_handle)
            .await
            .expect("register classified Bob");
        let callback_calls = Arc::new(AtomicUsize::new(0));
        let observed_callback_calls = Arc::clone(&callback_calls);

        let result = coordinator
            .commit_room_messages_if_members_with_hook(
                &room_id,
                &[alice, bob],
                vec![two_frame_batch(alice), two_frame_batch(bob)],
                vec![],
                Box::new(move || {
                    Box::pin(async move {
                        if hook_errors {
                            anyhow::bail!("injected classified hook failure");
                        }
                        Ok(false)
                    })
                }),
                Box::new(move |_| {
                    observed_callback_calls.fetch_add(1, Ordering::AcqRel);
                    true
                }),
            )
            .await;

        if hook_errors {
            assert!(result.is_err());
        } else {
            assert_eq!(
                result.expect("hook rejection is a transaction outcome"),
                RoomMessageTransactionOutcome::HookRejected
            );
        }
        assert_eq!(callback_calls.load(Ordering::Acquire), 0);
        assert_eq!(
            metrics
                .websocket_deliveries_canceled
                .load(Ordering::Relaxed),
            4,
            "every pre-commit reservation must be canceled exactly once"
        );
        for (sender, receiver, player) in [
            (&alice_sender, &mut alice_receiver, alice),
            (&bob_sender, &mut bob_receiver, bob),
        ] {
            let unexpected_frame = receiver.try_recv();
            assert!(matches!(
                unexpected_frame,
                Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
            ));
            for _ in 0..2 {
                sender
                    .try_send(Arc::new(ServerMessage::Pong), Some(room_id))
                    .unwrap_or_else(|error| {
                        panic!(
                            "hook_errors={hook_errors}: reservations for {player} leaked: {error:?}"
                        )
                    });
            }
            for _ in 0..2 {
                assert!(receiver
                    .recv()
                    .await
                    .expect("classified queue remains accountable")
                    .is_some());
            }
        }
    }
}

#[tokio::test]
async fn panicking_commit_hook_releases_and_accounts_every_reservation() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0490);
    let alice = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0491);
    let bob = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0492);
    let (alice_handle, alice_sender, _alice_next, mut alice_receiver) =
        classified_room_member(room_id, alice).await;
    let (bob_handle, bob_sender, _bob_next, mut bob_receiver) =
        classified_room_member(room_id, bob).await;
    coordinator
        .register_local_client(alice, Some(room_id), alice_handle)
        .await
        .expect("register classified Alice");
    coordinator
        .register_local_client(bob, Some(room_id), bob_handle)
        .await
        .expect("register classified Bob");

    let transaction = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            coordinator
                .commit_room_messages_if_members_with_hook(
                    &room_id,
                    &[alice, bob],
                    vec![two_frame_batch(alice), two_frame_batch(bob)],
                    vec![],
                    Box::new(|| {
                        Box::pin(async {
                            panic!("sentinel commit hook panic");
                        })
                    }),
                    Box::new(|_| true),
                )
                .await
        })
    };
    let join_error = transaction
        .await
        .expect_err("a panicking commit hook must surface as a job panic");
    let panic_message = join_error
        .try_into_panic()
        .expect("the failure must be the hook panic, not a cancellation");
    assert!(
        panic_message
            .downcast_ref::<&'static str>()
            .is_some_and(|message| message.contains("sentinel commit hook panic")),
        "the panic must be the sentinel commit hook panic"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        4,
        "every reservation released by the panic must be counted exactly once"
    );
    for (receiver, player) in [(&mut alice_receiver, alice), (&mut bob_receiver, bob)] {
        let unexpected_frame = receiver.try_recv();
        assert!(
            matches!(
                unexpected_frame,
                Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
            ),
            "a panicking hook must deliver no frame to {player}"
        );
    }
    for (sender, receiver, player) in [
        (&alice_sender, &mut alice_receiver, alice),
        (&bob_sender, &mut bob_receiver, bob),
    ] {
        for _ in 0..2 {
            sender
                .try_send(Arc::new(ServerMessage::Pong), Some(room_id))
                .unwrap_or_else(|error| {
                    panic!("reservations for {player} leaked after the panic: {error:?}")
                });
        }
        for _ in 0..2 {
            assert!(receiver
                .recv()
                .await
                .expect("classified queue remains accountable")
                .is_some());
        }
    }
}

#[tokio::test]
async fn panicking_phase_callback_accounts_remaining_frames_and_never_delivers_phase_one() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0493);
    let player = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0494);
    let (handle, sender, _next, mut receiver) = classified_room_member(room_id, player).await;
    coordinator
        .register_local_client(player, Some(room_id), handle)
        .await
        .expect("register classified transaction member");

    let transaction = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            coordinator
                .commit_room_messages_if_members_with_hook(
                    &room_id,
                    &[player],
                    vec![two_frame_batch(player)],
                    vec![],
                    Box::new(|| Box::pin(async { Ok(true) })),
                    Box::new(|_| panic!("sentinel phase callback panic")),
                )
                .await
        })
    };
    let join_error = transaction
        .await
        .expect_err("a panicking phase callback must surface as a job panic");
    let panic_message = join_error
        .try_into_panic()
        .expect("the failure must be the callback panic, not a cancellation");
    assert!(
        panic_message
            .downcast_ref::<&'static str>()
            .is_some_and(|message| message.contains("sentinel phase callback panic")),
        "the panic must be the sentinel phase callback panic"
    );
    let phase_zero = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("phase zero must stay delivered")
        .expect("phase zero read must not hang")
        .expect("classified queue remains accountable");
    assert!(
        matches!(
            phase_zero.payload,
            crate::coordination::outbound_queue::OutboundPayload::Message(ref message)
                if matches!(message.as_ref(), ServerMessage::Pong)
        ),
        "phase zero must be the only delivered frame, got {phase_zero:?}"
    );
    let unexpected_phase_one = receiver.try_recv();
    assert!(matches!(
        unexpected_phase_one,
        Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
    ));
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        1,
        "the unpublished phase-one frame released by the panic must be counted"
    );
    for _ in 0..2 {
        sender
            .try_send(Arc::new(ServerMessage::Pong), Some(room_id))
            .expect("the released phase-one permit must free capacity");
    }
    for _ in 0..2 {
        assert!(receiver
            .recv()
            .await
            .expect("classified queue remains accountable")
            .is_some());
    }
}

#[tokio::test]
async fn panicking_broadcast_replay_hook_releases_and_accounts_every_reservation() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0495);
    let alice = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0496);
    let bob = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0497);
    let (alice_handle, alice_sender, _alice_next, mut alice_receiver) =
        classified_room_member(room_id, alice).await;
    let (bob_handle, bob_sender, _bob_next, mut bob_receiver) =
        classified_room_member(room_id, bob).await;
    coordinator
        .register_local_client(alice, Some(room_id), alice_handle)
        .await
        .expect("register classified Alice");
    coordinator
        .register_local_client(bob, Some(room_id), bob_handle)
        .await
        .expect("register classified Bob");

    let broadcast = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            coordinator
                .broadcast_to_room_if_members_with_hook(
                    &room_id,
                    &[alice, bob],
                    Arc::new(ServerMessage::Pong),
                    Box::new(|| {
                        Box::pin(async {
                            panic!("sentinel replay hook panic");
                        })
                    }),
                )
                .await
        })
    };
    let join_error = broadcast
        .await
        .expect_err("a panicking replay hook must surface as a job panic");
    let panic_message = join_error
        .try_into_panic()
        .expect("the failure must be the hook panic, not a cancellation");
    assert!(
        panic_message
            .downcast_ref::<&'static str>()
            .is_some_and(|message| message.contains("sentinel replay hook panic")),
        "the panic must be the sentinel replay hook panic"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        2,
        "every reservation released by the panic must be counted exactly once"
    );
    for (receiver, player) in [(&mut alice_receiver, alice), (&mut bob_receiver, bob)] {
        let unexpected_frame = receiver.try_recv();
        assert!(
            matches!(
                unexpected_frame,
                Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
            ),
            "a panicking replay hook must deliver no frame to {player}"
        );
    }
    for (sender, receiver, player) in [
        (&alice_sender, &mut alice_receiver, alice),
        (&bob_sender, &mut bob_receiver, bob),
    ] {
        sender
            .try_send(Arc::new(ServerMessage::Pong), Some(room_id))
            .unwrap_or_else(|error| {
                panic!("reservations for {player} leaked after the panic: {error:?}")
            });
        assert!(receiver
            .recv()
            .await
            .expect("classified queue remains accountable")
            .is_some());
    }
}

#[tokio::test]
async fn room_transaction_commits_every_phase_zero_frame_before_phase_one() {
    let coordinator = InMemoryMessageCoordinator::new();
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0430);
    let joiner = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0431);
    let incumbent = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0432);
    let (joiner_tx, mut joiner_rx) = mpsc::channel(1);
    let (incumbent_tx, mut incumbent_rx) = mpsc::channel(1);
    for (player, sender) in [(joiner, joiner_tx), (incumbent, incumbent_tx)] {
        coordinator
            .register_local_client(
                player,
                Some(room_id),
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            )
            .await
            .expect("register phased transaction member");
    }

    let outcome = coordinator
        .commit_room_messages_if_members_with_hook(
            &room_id,
            &[joiner, incumbent],
            vec![
                RoomRecipientMessages::in_order(joiner, vec![Arc::new(ServerMessage::Pong)]),
                RoomRecipientMessages::from_first_phase(
                    incumbent,
                    1,
                    vec![Arc::new(ServerMessage::Error {
                        message: "phase one".to_string(),
                        error_code: None,
                    })],
                ),
            ],
            vec![],
            Box::new(|| Box::pin(async { Ok(true) })),
            Box::new(|failed_phase_zero| {
                assert_eq!(failed_phase_zero, 0);
                let joiner_phase = joiner_rx.try_recv();
                assert!(matches!(joiner_phase.as_deref(), Ok(ServerMessage::Pong)));
                let incumbent_phase = incumbent_rx.try_recv();
                assert!(matches!(
                    incumbent_phase,
                    Err(mpsc::error::TryRecvError::Empty)
                ));
                true
            }),
        )
        .await
        .expect("phased transaction succeeds");

    assert_eq!(outcome, RoomMessageTransactionOutcome::Committed);
    assert!(matches!(
        incumbent_rx.recv().await.as_deref(),
        Some(ServerMessage::Error { message, .. }) if message == "phase one"
    ));
}

#[tokio::test]
async fn empty_member_batch_retains_identity_validation_before_phase_one() {
    for replacement_kind in [
        None,
        Some(ControlQueueKind::Legacy),
        Some(ControlQueueKind::Classified),
    ] {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(1),
            Arc::clone(&metrics),
        ));
        let room_id = RoomId::new_v4();
        let empty_member = PlayerId::new_v4();
        let phase_one_member = PlayerId::new_v4();
        let (empty_handle, empty_next_generation, mut empty_receiver, _empty_legacy_sender) =
            match replacement_kind {
                Some(ControlQueueKind::Classified) => {
                    let (handle, _current, next, receiver) =
                        classified_room_member(room_id, empty_member).await;
                    (
                        handle,
                        Some(next),
                        ControlReceiver::Classified(receiver),
                        None,
                    )
                }
                None | Some(ControlQueueKind::Legacy) => {
                    let (sender, receiver) = mpsc::channel(1);
                    (
                        ClientDeliveryHandle::new(
                            sender.clone(),
                            ConnectionCloseSignal::detached(),
                        ),
                        None,
                        ControlReceiver::Legacy(receiver),
                        Some(sender),
                    )
                }
            };
        let (phase_one_tx, mut phase_one_rx) = mpsc::channel(1);
        phase_one_tx
            .try_send(Arc::new(ServerMessage::Pong))
            .expect("prefill the phase-one recipient");
        coordinator
            .register_local_client(empty_member, Some(room_id), empty_handle)
            .await
            .expect("register the identity-only member");
        coordinator
            .register_local_client(
                phase_one_member,
                Some(room_id),
                ClientDeliveryHandle::new(phase_one_tx.clone(), ConnectionCloseSignal::detached()),
            )
            .await
            .expect("register the phase-one member");
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let callback_calls = Arc::new(AtomicUsize::new(0));
        let transaction = {
            let coordinator = Arc::clone(&coordinator);
            let hook_calls = Arc::clone(&hook_calls);
            let callback_calls = Arc::clone(&callback_calls);
            tokio::spawn(async move {
                coordinator
                    .commit_room_messages_if_members_with_hook(
                        &room_id,
                        &[empty_member, phase_one_member],
                        vec![
                            RoomRecipientMessages::in_order(empty_member, Vec::new()),
                            RoomRecipientMessages::from_first_phase(
                                phase_one_member,
                                1,
                                vec![Arc::new(ServerMessage::Pong)],
                            ),
                        ],
                        vec![],
                        Box::new(move || {
                            Box::pin(async move {
                                hook_calls.fetch_add(1, Ordering::AcqRel);
                                Ok(true)
                            })
                        }),
                        Box::new(move |failed_phase_zero| {
                            assert_eq!(failed_phase_zero, 0);
                            callback_calls.fetch_add(1, Ordering::AcqRel);
                            true
                        }),
                    )
                    .await
            })
        };
        wait_for_counter("the sole physical frame is waiting", 10_000, || {
            metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed)
                == 1
        })
        .await;

        let mut replacement_receiver = None;
        if let Some(kind) = replacement_kind {
            let replacement_handle = match kind {
                ControlQueueKind::Legacy => {
                    let (sender, receiver) = mpsc::channel(1);
                    replacement_receiver = Some(ControlReceiver::Legacy(receiver));
                    ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached())
                }
                ControlQueueKind::Classified => ClientDeliveryHandle {
                    sender: empty_next_generation
                        .expect("classified replacement generation exists"),
                    close: ConnectionCloseSignal::detached(),
                },
            };
            coordinator
                .local_clients
                .write()
                .await
                .insert(empty_member, replacement_handle);
        }
        assert!(matches!(
            phase_one_rx.recv().await.as_deref(),
            Some(ServerMessage::Pong)
        ));

        let outcome = transaction
            .await
            .expect("sparse transaction task must not panic")
            .expect("sparse routing result is not an infrastructure failure");
        if replacement_kind.is_some() {
            assert_eq!(outcome, RoomMessageTransactionOutcome::RoutingChanged);
            assert_eq!(hook_calls.load(Ordering::Acquire), 0);
            assert_eq!(callback_calls.load(Ordering::Acquire), 0);
            assert_eq!(
                metrics
                    .websocket_deliveries_canceled
                    .load(Ordering::Relaxed),
                1,
                "the phase-one permit must be canceled when the empty member's sender changes"
            );
            let unexpected_phase_one = phase_one_rx.try_recv();
            assert!(matches!(
                unexpected_phase_one,
                Err(mpsc::error::TryRecvError::Empty)
            ));
            if let Some(receiver) = replacement_receiver.as_mut() {
                receiver.assert_empty("legacy replacement identity-only queue");
            }
        } else {
            assert_eq!(outcome, RoomMessageTransactionOutcome::Committed);
            assert_eq!(hook_calls.load(Ordering::Acquire), 1);
            assert_eq!(callback_calls.load(Ordering::Acquire), 1);
            let committed_phase_one = phase_one_rx
                .try_recv()
                .expect("accepted sparse transaction must enqueue phase one");
            assert!(matches!(committed_phase_one.as_ref(), ServerMessage::Pong));
        }
        empty_receiver.assert_empty("identity-only member queue");
        phase_one_tx
            .try_send(Arc::new(ServerMessage::Pong))
            .expect("sparse transaction must leave phase-one capacity reusable");
        let capacity_probe = phase_one_rx
            .try_recv()
            .expect("phase-one capacity probe must be queued");
        assert!(matches!(capacity_probe.as_ref(), ServerMessage::Pong));
    }
}

#[tokio::test]
async fn failed_phase_zero_can_cancel_every_dependent_phase_one_frame() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    );
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0440);
    let joiner = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0441);
    let incumbent = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0442);
    let (joiner_tx, mut joiner_rx) = crate::coordination::outbound_queue::channel(1, 1);
    joiner_tx.set_protocol_version(3);
    joiner_tx
        .try_enqueue_transition(
            Arc::new(ServerMessage::SpectatorJoined(Box::new(
                SpectatorJoinedPayload {
                    room_id,
                    room_code: "phase-zero-close".to_string(),
                    spectator_id: joiner,
                    game_name: "phase-zero-close".to_string(),
                    current_players: Vec::new(),
                    current_spectators: Vec::new(),
                    lobby_state: LobbyState::Lobby,
                    reason: None,
                },
            ))),
            1,
        )
        .expect("initialize classified actor generation");
    joiner_rx
        .recv()
        .await
        .expect("classified actor receiver remains open")
        .expect("classified actor transition is queued");
    let mut joiner_delivery =
        ClientDeliveryHandle::classified(joiner_tx, ConnectionCloseSignal::detached());
    joiner_delivery.sender = joiner_delivery.sender.next_generation();
    coordinator
        .register_local_client(joiner, Some(room_id), joiner_delivery)
        .await
        .expect("register classified actor");
    let (incumbent_tx, mut incumbent_rx) = mpsc::channel(1);
    coordinator
        .register_local_client(
            incumbent,
            Some(room_id),
            ClientDeliveryHandle::new(incumbent_tx, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("register dependent incumbent");
    let observed_failures = Arc::new(AtomicUsize::new(0));
    let callback_observation = Arc::clone(&observed_failures);

    let outcome = coordinator
        .commit_room_messages_if_members_with_hook(
            &room_id,
            &[joiner, incumbent],
            vec![
                RoomRecipientMessages::in_order(joiner, vec![Arc::new(ServerMessage::Pong)]),
                RoomRecipientMessages::from_first_phase(
                    incumbent,
                    1,
                    vec![Arc::new(ServerMessage::Pong)],
                ),
            ],
            vec![],
            Box::new(move || {
                Box::pin(async move {
                    joiner_rx.close();
                    Ok(true)
                })
            }),
            Box::new(move |failed_phase_zero| {
                callback_observation.store(failed_phase_zero, Ordering::Release);
                false
            }),
        )
        .await
        .expect("post-commit closure is reported as degraded delivery");

    assert_eq!(
        outcome,
        RoomMessageTransactionOutcome::CommittedDegraded { failed_frames: 2 }
    );
    assert_eq!(observed_failures.load(Ordering::Acquire), 1);
    let unexpected = incumbent_rx.try_recv();
    assert!(matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)));
    assert_eq!(
        metrics
            .websocket_deliveries_channel_closed
            .load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn room_transaction_reserves_slow_recipients_in_one_timeout_window() {
    let metrics = Arc::new(ServerMetrics::new());
    let timeout_window = Duration::from_secs(5);
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        timeout_window,
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0450);
    let alice = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0451);
    let bob = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0452);
    let (alice_tx, _alice_rx) = mpsc::channel(1);
    let (bob_tx, _bob_rx) = mpsc::channel(1);
    for (player, sender) in [(alice, alice_tx), (bob, bob_tx)] {
        sender
            .try_send(Arc::new(ServerMessage::Pong))
            .expect("fill recipient queue");
        coordinator
            .register_local_client(
                player,
                Some(room_id),
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            )
            .await
            .expect("register slow transaction member");
    }

    let transaction = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            coordinator
                .commit_room_messages_if_members_with_hook(
                    &room_id,
                    &[alice, bob],
                    vec![
                        RoomRecipientMessages::in_order(alice, vec![Arc::new(ServerMessage::Pong)]),
                        RoomRecipientMessages::in_order(bob, vec![Arc::new(ServerMessage::Pong)]),
                    ],
                    vec![],
                    Box::new(|| Box::pin(async { Ok(true) })),
                    Box::new(|_| true),
                )
                .await
        })
    };
    wait_for_counter(
        "both recipient reservations reached backpressure",
        10_000,
        || {
            metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed)
                == 2
        },
    )
    .await;

    tokio::time::advance(timeout_window - Duration::from_millis(1)).await;
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0
    );
    tokio::time::advance(Duration::from_millis(1)).await;
    wait_for_counter("both slow recipients expired together", 10_000, || {
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed)
            == 2
    })
    .await;

    assert_eq!(
        transaction
            .await
            .expect("transaction task must not panic")
            .expect("backpressure is a routing outcome"),
        RoomMessageTransactionOutcome::RoutingChanged
    );
}

#[tokio::test]
async fn room_transaction_hook_error_delivers_no_partial_frames() {
    let coordinator = InMemoryMessageCoordinator::new();
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0400);
    let alice = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0401);
    let bob = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0402);
    let (alice_tx, mut alice_rx) = mpsc::channel(2);
    let (bob_tx, mut bob_rx) = mpsc::channel(2);
    for (player, sender) in [(alice, alice_tx), (bob, bob_tx)] {
        coordinator
            .register_local_client(
                player,
                Some(room_id),
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            )
            .await
            .expect("register transaction member");
    }

    let result = coordinator
        .commit_room_messages_if_members_with_hook(
            &room_id,
            &[alice, bob],
            vec![two_frame_batch(alice), two_frame_batch(bob)],
            vec![],
            Box::new(|| Box::pin(async { anyhow::bail!("injected finalize failure") })),
            Box::new(|_| true),
        )
        .await;

    assert!(result.is_err(), "fallible commit hook error must propagate");
    for receiver in [&mut alice_rx, &mut bob_rx] {
        let unexpected = receiver.try_recv();
        assert!(matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)));
    }
}

#[tokio::test]
async fn receiver_close_during_commit_hook_degrades_without_suppressing_healthy_phases() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    );
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0403);
    let healthy = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0404);
    let closing = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0405);
    let (healthy_tx, mut healthy_rx) = mpsc::channel(2);
    coordinator
        .register_local_client(
            healthy,
            Some(room_id),
            ClientDeliveryHandle::new(healthy_tx, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("register healthy member");
    let (closing_tx, mut closing_rx) = crate::coordination::outbound_queue::channel(1, 2);
    closing_tx.set_protocol_version(3);
    closing_tx
        .try_enqueue_transition(
            Arc::new(ServerMessage::SpectatorJoined(Box::new(
                SpectatorJoinedPayload {
                    room_id,
                    room_code: "transaction-close".to_string(),
                    spectator_id: closing,
                    game_name: "transaction-close".to_string(),
                    current_players: Vec::new(),
                    current_spectators: Vec::new(),
                    lobby_state: LobbyState::Lobby,
                    reason: None,
                },
            ))),
            1,
        )
        .expect("advance the classified queue into the transaction room");
    closing_rx
        .recv()
        .await
        .expect("transition queue remains accountable")
        .expect("room transition is queued");
    let mut closing_delivery =
        ClientDeliveryHandle::classified(closing_tx, ConnectionCloseSignal::detached());
    closing_delivery.sender = closing_delivery.sender.next_generation();
    coordinator
        .register_local_client(closing, Some(room_id), closing_delivery)
        .await
        .expect("register closing member");
    let after_first_phase_calls = Arc::new(AtomicUsize::new(0));
    let callback_calls = Arc::clone(&after_first_phase_calls);

    let outcome = coordinator
        .commit_room_messages_if_members_with_hook(
            &room_id,
            &[healthy, closing],
            vec![two_frame_batch(healthy), two_frame_batch(closing)],
            vec![],
            Box::new(move || {
                Box::pin(async move {
                    closing_rx.close();
                    Ok(true)
                })
            }),
            Box::new(move |_| {
                callback_calls.fetch_add(1, Ordering::AcqRel);
                true
            }),
        )
        .await
        .expect("post-commit close is a degraded outcome, not an infrastructure error");

    assert_eq!(
        outcome,
        RoomMessageTransactionOutcome::CommittedDegraded { failed_frames: 2 }
    );
    assert_eq!(after_first_phase_calls.load(Ordering::Acquire), 1);
    assert!(matches!(
        healthy_rx.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    assert!(matches!(
        healthy_rx.recv().await.as_deref(),
        Some(ServerMessage::Error { message, .. }) if message == "tailored plan marker"
    ));
    assert_eq!(
        metrics
            .websocket_deliveries_channel_closed
            .load(Ordering::Relaxed),
        2,
        "every failed reserved frame is accounted after the durable commit"
    );
}

#[tokio::test]
async fn member_leave_while_second_frame_waits_aborts_whole_room_transaction() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0410);
    let stable = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0411);
    let leaving = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0412);
    let (stable_tx, mut stable_rx) = mpsc::channel(2);
    let (leaving_tx, mut leaving_rx) = mpsc::channel(2);
    leaving_tx
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("occupy one slot so the second transaction frame waits");
    for (player, sender) in [(stable, stable_tx), (leaving, leaving_tx)] {
        coordinator
            .register_local_client(
                player,
                Some(room_id),
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            )
            .await
            .expect("register transaction member");
    }

    let hook_called = Arc::new(AtomicBool::new(false));
    let transaction = {
        let coordinator = Arc::clone(&coordinator);
        let hook_called = Arc::clone(&hook_called);
        tokio::spawn(async move {
            coordinator
                .commit_room_messages_if_members_with_hook(
                    &room_id,
                    &[stable, leaving],
                    vec![two_frame_batch(stable), two_frame_batch(leaving)],
                    vec![],
                    Box::new(move || {
                        Box::pin(async move {
                            hook_called.store(true, Ordering::Release);
                            Ok(true)
                        })
                    }),
                    Box::new(|_| true),
                )
                .await
        })
    };

    wait_for_counter("every frame reservation was attempted", 10_000, || {
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed) >= 4
    })
    .await;
    coordinator
        .unregister_local_client(&leaving)
        .await
        .expect("publish the member leave");
    assert!(matches!(
        leaving_rx.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));

    assert_eq!(
        transaction
            .await
            .expect("transaction task must not panic")
            .expect("routing cancellation is not an infrastructure error"),
        RoomMessageTransactionOutcome::RoutingChanged
    );
    assert!(!hook_called.load(Ordering::Acquire));
    let unexpected_stable = stable_rx.try_recv();
    assert!(matches!(
        unexpected_stable,
        Err(mpsc::error::TryRecvError::Empty)
    ));
    let unexpected_leaving = leaving_rx.try_recv();
    assert!(matches!(
        unexpected_leaving,
        Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
    ));
}

#[tokio::test]
async fn full_recipient_queue_aborts_room_transaction_before_commit_hook() {
    let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_millis(10),
        Arc::new(ServerMetrics::new()),
    );
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0420);
    let stable = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0421);
    let blocked = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0422);
    let (stable_tx, mut stable_rx) = mpsc::channel(2);
    let (blocked_tx, _blocked_rx) = mpsc::channel(2);
    blocked_tx.try_send(Arc::new(ServerMessage::Pong)).unwrap();
    blocked_tx.try_send(Arc::new(ServerMessage::Pong)).unwrap();
    for (player, sender) in [(stable, stable_tx), (blocked, blocked_tx)] {
        coordinator
            .register_local_client(
                player,
                Some(room_id),
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            )
            .await
            .expect("register transaction member");
    }
    let hook_called = Arc::new(AtomicBool::new(false));
    let hook_marker = Arc::clone(&hook_called);

    let outcome = coordinator
        .commit_room_messages_if_members_with_hook(
            &room_id,
            &[stable, blocked],
            vec![two_frame_batch(stable), two_frame_batch(blocked)],
            vec![],
            Box::new(move || {
                Box::pin(async move {
                    hook_marker.store(true, Ordering::Release);
                    Ok(true)
                })
            }),
            Box::new(|_| true),
        )
        .await
        .expect("backpressure cancellation is not an infrastructure error");

    assert_eq!(outcome, RoomMessageTransactionOutcome::RoutingChanged);
    assert!(!hook_called.load(Ordering::Acquire));
    let unexpected = stable_rx.try_recv();
    assert!(matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)));
}

#[tokio::test]
async fn targeted_bus_delivery_scopes_stamped_data_to_the_recipient_room() {
    // Issue #446: `handle_bus_message` routed targeted messages through the
    // UNSCOPED `send_to_player`, so a server-stamped relay `GameData` (which
    // needs its room context to classify) failed closed and loud-closed an
    // innocent recipient. Room-scoped dispatch delivers it instead.
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    );
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0400);
    let sender_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0401);
    let recipient_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0402);
    let (sender, mut receiver) = crate::coordination::outbound_queue::channel(2, 2);
    sender.set_protocol_version(3);
    let (close, close_listener) = ConnectionCloseSignal::channel();

    // Establish the queue's room scope the way a real join baseline does, and
    // advance the handle to the generation that scope was set under.
    sender
        .try_enqueue_transition(
            Arc::new(ServerMessage::RoomJoined(Box::new(
                crate::protocol::RoomJoinedPayload {
                    room_id,
                    room_code: "BUS404".to_string(),
                    player_id: recipient_id,
                    game_name: "bus-game".to_string(),
                    max_players: 4,
                    supports_authority: false,
                    current_players: Vec::new(),
                    is_authority: false,
                    lobby_state: crate::protocol::LobbyState::Lobby,
                    ready_players: Vec::new(),
                    relay_type: "udp".to_string(),
                    current_spectators: Vec::new(),
                    ice_servers: Vec::new(),
                    reconnection_token: None,
                },
            ))),
            1,
        )
        .expect("the join baseline transition establishes the room scope");
    let mut handle = ClientDeliveryHandle::classified(sender, close);
    handle.sender = handle.sender.next_generation();

    coordinator
        .register_local_client(recipient_id, Some(room_id), handle)
        .await
        .expect("register targeted recipient in its room");

    let sequenced = crate::distributed::SequencedMessage {
        sequence_id: 1,
        instance_id: uuid::Uuid::new_v4(),
        timestamp: jiff::Timestamp::now(),
        message: contended_game_data(sender_id),
        room_id: Some(room_id),
        target_player: Some(recipient_id),
        excluded_players: Vec::new(),
    };
    coordinator
        .handle_bus_message(sequenced)
        .await
        .expect("a targeted bus message delivers through the recipient's room scope");

    let baseline = receiver
        .try_recv()
        .expect("the queued join baseline is still delivered");
    assert!(matches!(
        baseline.payload,
        crate::coordination::outbound_queue::OutboundPayload::Message(_)
    ));
    let queued = receiver
        .try_recv()
        .expect("the stamped game data reaches the targeted recipient");
    assert_eq!(
        queued.metadata.as_ref().map(|metadata| metadata.room_id),
        Some(room_id),
        "the delivery must carry the recipient's room context"
    );
    match queued.payload {
        crate::coordination::outbound_queue::OutboundPayload::Message(message) => {
            assert!(
                matches!(message.as_ref(), ServerMessage::GameData { .. }),
                "the stamped game data itself reaches the recipient"
            );
        }
        other => panic!("expected queued game data, got {other:?}"),
    }
    assert_eq!(
        close_listener.requested_reason(),
        None,
        "the innocent recipient must not be fail-closed by a cross-instance delivery"
    );
}

#[tokio::test]
async fn bus_room_broadcast_honors_the_sequenced_exclusion_list() {
    // Issue #581: `handle_bus_message` dispatched on `(target_player, room_id)`
    // only, so a loopback room broadcast carrying `excluded_players` echoed to
    // the excluded player (e.g. a relayed frame's original sender) instead of
    // skipping them.
    let coordinator = InMemoryMessageCoordinator::new();
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0403);
    let sender_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0404);
    let recipient_id = PlayerId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_0405);
    let (sender, mut sender_receiver) = mpsc::channel(2);
    let (recipient, mut recipient_receiver) = mpsc::channel(2);
    coordinator
        .register_local_client(
            sender_id,
            Some(room_id),
            ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("register the excluded room member");
    coordinator
        .register_local_client(
            recipient_id,
            Some(room_id),
            ClientDeliveryHandle::new(recipient, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("register the remaining room member");

    let sequenced = crate::distributed::SequencedMessage {
        sequence_id: 1,
        instance_id: uuid::Uuid::new_v4(),
        timestamp: jiff::Timestamp::now(),
        message: ServerMessage::Pong,
        room_id: Some(room_id),
        target_player: None,
        excluded_players: vec![sender_id],
    };
    coordinator
        .handle_bus_message(sequenced)
        .await
        .expect("a room-broadcast bus message delivers to the remaining members");

    let delivered = recipient_receiver
        .try_recv()
        .expect("the non-excluded member still receives the bus broadcast");
    assert!(
        matches!(delivered.as_ref(), ServerMessage::Pong),
        "the broadcast payload itself reaches the non-excluded member"
    );
    let excluded_delivery = sender_receiver.try_recv();
    assert!(
        matches!(excluded_delivery, Err(mpsc::error::TryRecvError::Empty)),
        "the excluded player must not receive the bus broadcast"
    );
}

fn observer_test_baseline(room_id: RoomId, spectator_id: PlayerId) -> Arc<ServerMessage> {
    Arc::new(ServerMessage::SpectatorJoined(Box::new(
        SpectatorJoinedPayload {
            room_id,
            room_code: "OBS001".to_string(),
            spectator_id,
            game_name: "observer-routing".to_string(),
            current_players: Vec::new(),
            current_spectators: Vec::new(),
            lobby_state: LobbyState::Lobby,
            reason: None,
        },
    )))
}

#[tokio::test]
async fn observer_initial_snapshot_fences_data_and_failed_baselines_never_publish() {
    for failure in [None, Some(false), Some(true)] {
        let coordinator = Arc::new(InMemoryMessageCoordinator::new());
        let room = RoomId::new_v4();
        let seated = PlayerId::new_v4();
        let observer = PlayerId::new_v4();
        let (sender, mut seated_receiver) = mpsc::channel(8);
        coordinator
            .register_local_client(
                seated,
                Some(room),
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            )
            .await
            .expect("seated route");
        let (sender, receiver) = crate::coordination::outbound_queue::channel(8, 8);
        sender.set_protocol_version(3);
        let mut observer_receiver = ControlReceiver::Classified(receiver);
        let mut delivery =
            ClientDeliveryHandle::classified(sender, ConnectionCloseSignal::detached());
        delivery.sender = delivery.sender.next_generation();
        let retained_delivery = delivery.clone();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let registration = {
            let coordinator = Arc::clone(&coordinator);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            tokio::spawn(async move {
                coordinator
                    .register_local_spectator_with_initial_message_async(
                        observer,
                        room,
                        delivery,
                        &move || failure != Some(false),
                        None,
                        None,
                        Box::new(move |members| {
                            Box::pin(async move {
                                assert_eq!(
                                    members,
                                    vec![seated],
                                    "observer is not a seated baseline member"
                                );
                                entered.notify_one();
                                release.notified().await;
                                if failure == Some(true) {
                                    anyhow::bail!("injected observer baseline failure");
                                }
                                Ok(observer_test_baseline(room, observer))
                            })
                        }),
                    )
                    .await
            })
        };
        entered.notified().await;
        let mut broadcast =
            Box::pin(coordinator.broadcast_to_room(&room, Arc::new(contended_game_data(seated))));
        assert!(
            futures_util::poll!(broadcast.as_mut()).is_pending(),
            "data must wait for the observer's fenced baseline"
        );
        release.notify_one();
        let outcome = registration.await.expect("registration task");
        match failure {
            None => assert_eq!(outcome.expect("baseline"), DeliveryOutcome::Delivered),
            Some(false) => assert_eq!(
                outcome.expect("canceled baseline"),
                DeliveryOutcome::Canceled
            ),
            Some(true) => assert!(outcome
                .expect_err("builder failure")
                .to_string()
                .contains("injected")),
        }
        broadcast.await.expect("post-baseline data");
        let healthy_seated_data = seated_receiver.try_recv().expect("healthy seated data");
        assert!(matches!(
            healthy_seated_data.as_ref(),
            ServerMessage::GameData { .. }
        ));
        assert_eq!(
            coordinator
                .routed_player_ids(&room)
                .await
                .expect("seated roster"),
            Some(vec![seated])
        );
        if failure.is_some() {
            observer_receiver.assert_empty("failed observer baseline must never publish a route");
            continue;
        }
        assert!(matches!(
            observer_receiver
                .pop_message("observer baseline precedes data")
                .as_ref(),
            ServerMessage::SpectatorJoined(_)
        ));
        assert!(matches!(
            observer_receiver
                .pop_message("observer receives subsequent data")
                .as_ref(),
            ServerMessage::GameData { .. }
        ));
        assert!(coordinator
            .send_to_player_in_room_if_members(
                &seated,
                &room,
                &[seated],
                Arc::new(ServerMessage::Pong)
            )
            .await
            .expect("exact seated membership survives observer"));
        let received_message = seated_receiver
            .try_recv()
            .expect("seated exact-members frame");
        assert!(matches!(received_message.as_ref(), ServerMessage::Pong));

        // Leave reliable old-room data unread. The generation barrier must
        // drain this accepted frame before the terminal roomless transition.
        coordinator
            .broadcast_to_room(&room, Arc::new(contended_game_data(seated)))
            .await
            .expect("queue stale observer data before detach");
        let received_message = seated_receiver.try_recv().expect("seated pre-detach data");
        assert!(matches!(
            received_message.as_ref(),
            ServerMessage::GameData { .. }
        ));
        // A roomless generation transition must retire the observer route and
        // allow the same physical connection to become a seated member later.
        let mut lobby_delivery = retained_delivery;
        lobby_delivery.sender = lobby_delivery.sender.next_generation();
        lobby_delivery
            .sender
            .try_send(Arc::new(ServerMessage::RoomLeft), None)
            .expect("retire the observer queue generation");
        coordinator
            .register_local_client(observer, None, lobby_delivery.clone())
            .await
            .expect("observer detach");
        assert!(matches!(
            observer_receiver
                .pop_message("accepted reliable data precedes detach barrier")
                .as_ref(),
            ServerMessage::GameData { .. }
        ));
        assert!(matches!(
            observer_receiver
                .pop_message("roomless transition follows accepted data")
                .as_ref(),
            ServerMessage::RoomLeft
        ));
        coordinator
            .broadcast_to_room(&room, Arc::new(ServerMessage::Pong))
            .await
            .expect("old room after observer detach");
        observer_receiver.assert_empty("detached observer must not receive old-room traffic");
        coordinator
            .register_local_client(observer, Some(room), lobby_delivery)
            .await
            .expect("same identity now seated");
        let mut expected = vec![seated, observer];
        expected.sort_unstable();
        assert_eq!(
            coordinator
                .routed_player_ids(&room)
                .await
                .expect("new seated roster"),
            Some(expected)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn slow_observer_does_not_drop_healthy_observer_or_seated_broadcasts() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(5),
        Arc::clone(&metrics),
    ));
    let room = RoomId::new_v4();
    let seated = PlayerId::new_v4();
    let (sender, mut seated_receiver) = mpsc::channel(8);
    coordinator
        .register_local_client(
            seated,
            Some(room),
            ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("seated route");
    let mut observers = Vec::new();
    for capacity in [1, 8] {
        let observer = PlayerId::new_v4();
        let (sender, receiver) = mpsc::channel(capacity);
        let (close, listener) = ConnectionCloseSignal::channel();
        assert_eq!(
            coordinator
                .register_local_spectator_with_initial_message_async(
                    observer,
                    room,
                    ClientDeliveryHandle::new(sender, close),
                    &|| true,
                    None,
                    None,
                    Box::new(move |_| Box::pin(async move {
                        Ok(observer_test_baseline(room, observer))
                    })),
                )
                .await
                .expect("observer route"),
            DeliveryOutcome::Delivered
        );
        observers.push((receiver, listener));
    }
    let (mut healthy_receiver, healthy_close) = observers.pop().expect("healthy observer");
    let (mut slow_receiver, slow_close) = observers.pop().expect("slow observer");
    let received_message = healthy_receiver.try_recv().expect("healthy baseline");
    assert!(matches!(
        received_message.as_ref(),
        ServerMessage::SpectatorJoined(_)
    ));
    // The slow observer keeps its one-slot baseline queued while others drain.
    let broadcast = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            coordinator
                .broadcast_to_room(&room, Arc::new(contended_game_data(seated)))
                .await
        })
    };
    wait_for_counter("slow observer reached backpressure", 10_000, || {
        metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 1
    })
    .await;
    tokio::time::advance(Duration::from_secs(6)).await;
    broadcast
        .await
        .expect("broadcast task")
        .expect("isolated slow observer");
    assert_eq!(
        slow_close.requested_reason(),
        Some(CloseReason::SlowConsumer)
    );
    assert_eq!(healthy_close.requested_reason(), None);
    let seated_data = seated_receiver.try_recv().expect("seated data survives");
    assert!(matches!(
        seated_data.as_ref(),
        ServerMessage::GameData { .. }
    ));
    let healthy_observer_data = healthy_receiver
        .try_recv()
        .expect("healthy observer data survives");
    assert!(matches!(
        healthy_observer_data.as_ref(),
        ServerMessage::GameData { .. }
    ));
    let slow_baseline = slow_receiver
        .try_recv()
        .expect("only the slow baseline remains");
    assert!(matches!(
        slow_baseline.as_ref(),
        ServerMessage::SpectatorJoined(_)
    ));
    let unexpected_slow_message = slow_receiver.try_recv();
    assert!(unexpected_slow_message.is_err());
    coordinator
        .broadcast_to_room(&room, Arc::new(ServerMessage::Pong))
        .await
        .expect("healthy routes remain usable");
    let received_message = seated_receiver.try_recv().expect("next seated broadcast");
    assert!(matches!(received_message.as_ref(), ServerMessage::Pong));
    let received_message = healthy_receiver
        .try_recv()
        .expect("next healthy observer broadcast");
    assert!(matches!(received_message.as_ref(), ServerMessage::Pong));
    assert_eq!(
        coordinator
            .routed_player_ids(&room)
            .await
            .expect("seated roster"),
        Some(vec![seated])
    );
}

#[tokio::test]
async fn observer_close_after_reservation_does_not_abort_seated_transaction_phases() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    );
    let room = RoomId::new_v4();
    let seated = PlayerId::new_v4();
    let observer = PlayerId::new_v4();
    let (sender, mut seated_receiver) = mpsc::channel(4);
    coordinator
        .register_local_client(
            seated,
            Some(room),
            ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("seated route");
    let (sender, mut observer_receiver) = mpsc::channel(4);
    assert_eq!(
        coordinator
            .register_local_spectator_with_initial_message_async(
                observer,
                room,
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
                &|| true,
                None,
                None,
                Box::new(move |_| Box::pin(
                    async move { Ok(observer_test_baseline(room, observer)) }
                )),
            )
            .await
            .expect("observer route"),
        DeliveryOutcome::Delivered
    );
    let received_message = observer_receiver.try_recv().expect("observer baseline");
    assert!(matches!(
        received_message.as_ref(),
        ServerMessage::SpectatorJoined(_)
    ));
    let phase_callback_calls = Arc::new(AtomicUsize::new(0));
    let callback_calls = Arc::clone(&phase_callback_calls);
    let outcome = coordinator
        .commit_room_messages_if_members_with_hook(
            &room,
            &[seated],
            vec![two_frame_batch(seated)],
            vec![Arc::new(ServerMessage::Pong)],
            Box::new(move || {
                Box::pin(async move {
                    // Every recipient already has its permits. Only the observer
                    // disappears between membership validation and phase commit.
                    drop(observer_receiver);
                    Ok(true)
                })
            }),
            Box::new(move |seated_failures| {
                assert_eq!(
                    seated_failures, 0,
                    "observer failure must not cancel seated plans"
                );
                callback_calls.fetch_add(1, Ordering::Relaxed);
                true
            }),
        )
        .await
        .expect("observer closure is isolated");
    assert_eq!(outcome, RoomMessageTransactionOutcome::Committed);
    assert_eq!(phase_callback_calls.load(Ordering::Relaxed), 1);
    let phase_zero_message = seated_receiver.try_recv().expect("seated phase zero");
    assert!(matches!(phase_zero_message.as_ref(), ServerMessage::Pong));
    let phase_one_message = seated_receiver.try_recv().expect("seated phase one");
    assert!(
        matches!(phase_one_message.as_ref(), ServerMessage::Error { message, .. }
        if message == "tailored plan marker")
    );
    assert_eq!(
        metrics
            .websocket_deliveries_channel_closed
            .load(Ordering::Relaxed),
        1,
        "the failed observer still has its delivery outcome accounted"
    );
}

#[tokio::test]
async fn routed_pair_matches_seated_snapshot_through_route_changes() {
    let coordinator = InMemoryMessageCoordinator::new();
    let room = RoomId::from_u128(101);
    let other_room = RoomId::from_u128(102);
    let first = PlayerId::from_u128(1);
    let second = PlayerId::from_u128(2);
    let absent = PlayerId::from_u128(3);
    let (first_sender, _first_receiver) = mpsc::channel(4);
    let (second_sender, _second_receiver) = mpsc::channel(4);
    for (player, sender) in [(first, first_sender), (second, second_sender.clone())] {
        coordinator
            .register_local_client(
                player,
                Some(room),
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            )
            .await
            .unwrap();
    }
    for state in [
        "seated",
        "spectator",
        "other_room",
        "roomless",
        "missing_client",
    ] {
        match state {
            "spectator" => coordinator.set_spectator_route(second, true),
            "other_room" | "roomless" => {
                coordinator
                    .register_local_client(
                        second,
                        (state == "other_room").then_some(other_room),
                        ClientDeliveryHandle::new(
                            second_sender.clone(),
                            ConnectionCloseSignal::detached(),
                        ),
                    )
                    .await
                    .unwrap();
            }
            "missing_client" => {
                coordinator.local_clients.write().await.remove(&first);
            }
            _ => {}
        }
        for scope in [room, other_room, RoomId::nil()] {
            let members = coordinator
                .routed_player_ids(&scope)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                members.capacity(),
                members.len(),
                "state={state} room={scope}"
            );
            for (left, right) in [
                (first, second),
                (second, first),
                (first, first),
                (absent, second),
            ] {
                assert_eq!(
                    coordinator
                        .routed_player_pair(&scope, &left, &right)
                        .await
                        .unwrap(),
                    Some([members.contains(&left), members.contains(&right)]),
                    "state={state} room={scope}"
                );
            }
        }
    }
}

#[tokio::test]
async fn routed_pair_waits_for_the_routing_write_before_reading_both_routes() {
    let coordinator = InMemoryMessageCoordinator::new();
    let room = RoomId::new_v4();
    let player = PlayerId::new_v4();
    let held = coordinator
        .lock_player_routing_write(player, Some(room))
        .await;
    let mut read = Box::pin(coordinator.routed_player_pair(&room, &player, &player));
    assert!(futures_util::poll!(&mut read).is_pending());
    let (sender, _receiver) = mpsc::channel(4);
    coordinator
        .room_players
        .write()
        .await
        .entry(room)
        .or_default()
        .insert(player);
    coordinator.local_clients.write().await.insert(
        player,
        ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
    );
    drop(held);
    assert_eq!(read.await.unwrap(), Some([true, true]));
}

#[path = "../../tests/support/publication_reservation_tests.rs"]
mod publication_reservation_tests;

/// #1419: cancellation owns both completed batches and partially acquired slots.
#[tokio::test(start_paused = true)]
async fn dropping_room_transaction_accounts_completed_and_partial_reservations() {
    for filled in [1, 2] {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(60),
            metrics.clone(),
        );
        let room = RoomId::from_u128(700);
        let stable = PlayerId::from_u128(701);
        let blocked = PlayerId::from_u128(702);
        let members = [stable, blocked];
        let (stable_sender, mut stable_receiver) = mpsc::channel(2);
        let (blocked_sender, mut blocked_receiver) = mpsc::channel(2);
        let filler = Arc::new(ServerMessage::Error {
            message: "retained queue prefix".into(),
            error_code: None,
        });
        for _ in 0..filled {
            blocked_sender.try_send(filler.clone()).unwrap();
        }
        for (id, sender) in [
            (stable, stable_sender.clone()),
            (blocked, blocked_sender.clone()),
        ] {
            coordinator
                .register_local_client(
                    id,
                    Some(room),
                    ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
                )
                .await
                .unwrap();
        }
        let committed = AtomicBool::new(false);
        let mut transaction = coordinator.commit_room_messages_if_members_with_hook(
            &room,
            &members,
            vec![two_frame_batch(stable), two_frame_batch(blocked)],
            vec![],
            Box::new(|| {
                Box::pin(async {
                    committed.store(true, Ordering::Relaxed);
                    Ok(true)
                })
            }),
            Box::new(|_| panic!("a canceled reservation cannot reach phase commit")),
        );
        assert!(futures_util::poll!(tokio::task::unconstrained(transaction.as_mut())).is_pending());
        assert_eq!(
            stable_sender.capacity(),
            0,
            "both stable permits must be acquired"
        );
        assert_eq!(
            blocked_sender.capacity(),
            0,
            "the blocked peer must wait after acquiring its available slots"
        );
        drop(transaction);
        assert!(!committed.load(Ordering::Relaxed));
        assert_eq!(
            metrics
                .websocket_deliveries_canceled
                .load(Ordering::Relaxed),
            4 - filled,
            "filled={filled}: count every acquired permit once"
        );
        assert_eq!(
            metrics.websocket_messages_dropped.load(Ordering::Relaxed),
            1,
            "the unacquired parked attempt has its own drop accounting"
        );
        assert_eq!(
            metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
            5 - filled
        );
        let tail = stable_receiver.try_recv();
        assert!(matches!(tail, Err(mpsc::error::TryRecvError::Empty)));
        for _ in 0..filled {
            assert!(Arc::ptr_eq(&blocked_receiver.try_recv().unwrap(), &filler));
        }
        let tail = blocked_receiver.try_recv();
        assert!(matches!(tail, Err(mpsc::error::TryRecvError::Empty)));
        for (sender, receiver) in [
            (&stable_sender, &mut stable_receiver),
            (&blocked_sender, &mut blocked_receiver),
        ] {
            assert_eq!(sender.capacity(), 2, "cancellation must release every slot");
            for _ in 0..2 {
                sender.try_send(filler.clone()).unwrap();
            }
            for _ in 0..2 {
                assert!(Arc::ptr_eq(&receiver.try_recv().unwrap(), &filler));
            }
        }
    }
}

#[path = "../../tests/support/conditional_publication_tests.rs"]
mod conditional_publication_tests;

/// An owned classified reservation must not clone its delivery sender.
#[cfg(feature = "allocation-tracking")]
#[tokio::test]
async fn owned_control_reservation_moves_its_sender() {
    for closed in [false, true] {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(1),
            metrics.clone(),
        );
        let player = PlayerId::new_v4();
        let (sender, mut receiver) = crate::coordination::outbound_queue::channel(1, 2);
        let handle =
            ClientDeliveryHandle::classified(sender.clone(), ConnectionCloseSignal::detached());
        if closed {
            receiver.close();
        }
        let clones_before = sender.clone_operations_for_allocation_benchmark();
        let (_drain, drain) = watch::channel(false);
        let reservation = coordinator
            .reserve_one_if(player, handle, &|| true, drain, None, None)
            .await;
        let clones = sender.clone_operations_for_allocation_benchmark() - clones_before;
        match reservation {
            ConditionalDeliveryReservation::Reserved {
                permit,
                mut accounting,
                ..
            } => {
                assert!(!closed);
                assert!(permit.send(Arc::new(ServerMessage::Pong)).unwrap().enqueued);
                accounting.defuse();
                let queued = receiver.try_recv().unwrap();
                assert!(matches!(queued.payload,
                    crate::coordination::outbound_queue::OutboundPayload::Message(message)
                    if matches!(message.as_ref(), ServerMessage::Pong)));
            }
            ConditionalDeliveryReservation::ChannelClosed { .. } => assert!(closed),
            _ => panic!("unexpected reservation outcome"),
        }
        assert_eq!(
            clones, 0,
            "owned reservation cloned its sender: closed={closed}"
        );
        assert_eq!(
            metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
            1
        );
    }
}

/// Complete classified publications clone only the initial routing snapshot.
#[cfg(feature = "allocation-tracking")]
#[tokio::test]
async fn uniform_publication_clones_only_its_initial_routes() {
    for exact in [false, true] {
        let coordinator = InMemoryMessageCoordinator::new();
        let room = RoomId::new_v4();
        let members = [PlayerId::new_v4(), PlayerId::new_v4()];
        let mut queues = Vec::new();
        for &player in &members {
            let (sender, mut receiver) = crate::coordination::outbound_queue::channel(1, 2);
            sender.set_protocol_version(3);
            sender
                .try_enqueue_transition(
                    Arc::new(ServerMessage::SpectatorJoined(Box::new(
                        SpectatorJoinedPayload {
                            room_id: room,
                            room_code: "CLONE1".into(),
                            spectator_id: player,
                            game_name: "clone-control".into(),
                            current_players: vec![],
                            current_spectators: vec![],
                            lobby_state: LobbyState::Lobby,
                            reason: None,
                        },
                    ))),
                    1,
                )
                .unwrap();
            let transition = receiver.try_recv().unwrap();
            assert!(matches!(transition.payload,
                crate::coordination::outbound_queue::OutboundPayload::Message(received)
                if matches!(received.as_ref(), ServerMessage::SpectatorJoined(payload)
                    if payload.room_id == room && payload.spectator_id == player)));
            coordinator
                .register_local_client(
                    player,
                    Some(room),
                    ClientDeliveryHandle::classified_for_allocation_benchmark(
                        sender.clone(),
                        1,
                        ConnectionCloseSignal::detached(),
                    ),
                )
                .await
                .unwrap();
            let clones_before = sender.clone_operations_for_allocation_benchmark();
            queues.push((sender, receiver, clones_before));
        }
        let message = Arc::new(ServerMessage::Pong);
        let hooks = AtomicUsize::new(0);
        let hook = Box::new(|| {
            Box::pin(async {
                hooks.fetch_add(1, Ordering::Relaxed);
            }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        });
        let delivered = if exact {
            coordinator
                .broadcast_to_room_if_members_with_hook(&room, &members, message.clone(), hook)
                .await
                .unwrap()
        } else {
            coordinator
                .broadcast_to_room_with_hook(&room, message.clone(), hook)
                .await
                .unwrap()
        };
        assert!(delivered);
        assert_eq!(hooks.load(Ordering::Relaxed), 1);
        for (sender, mut receiver, clones_before) in queues {
            assert_eq!(
                sender.clone_operations_for_allocation_benchmark() - clones_before,
                1,
                "uniform publication copied an owned or borrowed route: exact={exact}"
            );
            let queued = receiver.try_recv().unwrap();
            assert!(matches!(queued.payload,
                crate::coordination::outbound_queue::OutboundPayload::Message(received)
                if Arc::ptr_eq(&received, &message)));
            let trailing = receiver.try_recv();
            assert!(matches!(
                trailing,
                Err(crate::coordination::outbound_queue::TryReceiveError::Empty)
            ));
        }
    }
}

/// Exact-membership uniform events reject malformed expected sets before replay.
#[tokio::test]
async fn uniform_publication_requires_the_exact_unique_member_set() {
    for kind in [ControlQueueKind::Legacy, ControlQueueKind::Classified] {
        let coordinator = InMemoryMessageCoordinator::new();
        let room = RoomId::new_v4();
        let members = [PlayerId::new_v4(), PlayerId::new_v4()];
        let mut receivers = Vec::new();
        for &player in &members {
            let (handle, receiver) = match kind {
                ControlQueueKind::Legacy => {
                    let (sender, receiver) = mpsc::channel(2);
                    (
                        ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
                        ControlReceiver::Legacy(receiver),
                    )
                }
                ControlQueueKind::Classified => {
                    let (handle, _, _, receiver) = classified_room_member(room, player).await;
                    (handle, ControlReceiver::Classified(receiver))
                }
            };
            coordinator
                .register_local_client(player, Some(room), handle)
                .await
                .unwrap();
            receivers.push(receiver);
        }
        let message = Arc::new(ServerMessage::Pong);
        for (expected, valid) in [
            (vec![], false),
            (vec![members[0]], false),
            (vec![members[0], members[0]], false),
            (vec![members[0], PlayerId::new_v4()], false),
            (vec![members[0], members[1], PlayerId::new_v4()], false),
            (vec![members[1], members[0]], true),
        ] {
            let hooks = AtomicUsize::new(0);
            let delivered = coordinator
                .broadcast_to_room_if_members_with_hook(
                    &room,
                    &expected,
                    message.clone(),
                    Box::new(|| {
                        Box::pin(async {
                            hooks.fetch_add(1, Ordering::Relaxed);
                        })
                    }),
                )
                .await
                .unwrap();
            assert_eq!(delivered, valid, "kind={kind:?} expected={expected:?}");
            assert_eq!(hooks.load(Ordering::Relaxed), usize::from(valid));
            for receiver in &mut receivers {
                if valid {
                    assert!(Arc::ptr_eq(&receiver.pop_message("exact event"), &message));
                }
                receiver.assert_empty("no unexpected event");
            }
        }
    }
}

/// #1455/#1456: cancellation resolves one attempt after routing locks are released.
#[tokio::test(start_paused = true)]
async fn canceled_targeted_delivery_releases_routes_and_accounts_once() {
    for room_scoped in [false, true] {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(5),
            Arc::clone(&metrics),
        );
        let player = PlayerId::from_u128(91);
        let room = RoomId::from_u128(92);
        let (sender, mut receiver) = mpsc::channel(1);
        let filler = Arc::new(ServerMessage::Pong);
        sender.try_send(filler.clone()).unwrap();
        let (close, listener) = ConnectionCloseSignal::channel();
        coordinator
            .register_local_client(player, Some(room), ClientDeliveryHandle::new(sender, close))
            .await
            .unwrap();
        let mut send = Box::pin(async {
            if room_scoped {
                let _ = coordinator
                    .send_to_player_in_room(&player, &room, Arc::new(ServerMessage::Pong))
                    .await?;
                Ok(())
            } else {
                coordinator
                    .send_to_player(&player, Arc::new(ServerMessage::Pong))
                    .await
            }
        });
        assert!(futures_util::poll!(send.as_mut()).is_pending());
        assert_eq!(
            metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed),
            1
        );
        // Registration must finish while the original capacity wait remains pending.
        let (replacement_sender, mut replacement_receiver) = mpsc::channel(1);
        coordinator
            .register_local_client(
                player,
                Some(room),
                ClientDeliveryHandle::new(replacement_sender, ConnectionCloseSignal::detached()),
            )
            .await
            .unwrap();
        drop(send);
        assert_eq!(listener.requested_reason(), None);
        assert_eq!(
            metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            metrics.websocket_messages_dropped.load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            metrics
                .websocket_deliveries_enqueued
                .load(Ordering::Relaxed),
            0
        );
        assert!(Arc::ptr_eq(&receiver.try_recv().unwrap(), &filler));
        coordinator
            .send_to_player(&player, filler.clone())
            .await
            .unwrap();
        assert!(Arc::ptr_eq(
            &replacement_receiver.try_recv().unwrap(),
            &filler
        ));
    }
}

/// #1465: discovering one route must not wait on unrelated membership work.
#[tokio::test]
async fn route_gate_discovery_does_not_wait_on_the_global_membership_map() {
    let coordinator = InMemoryMessageCoordinator::new();
    let player = PlayerId::new_v4();
    let old_room = RoomId::new_v4();
    let new_room = RoomId::new_v4();
    let (sender, _receiver) = mpsc::channel(4);
    coordinator
        .register_local_client(
            player,
            Some(old_room),
            ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
        )
        .await
        .unwrap();
    let _membership = coordinator.room_players.write().await;
    let mut discovery = Box::pin(coordinator.lock_player_routing_write(player, Some(new_room)));
    let acquired = futures_util::poll!(&mut discovery);
    assert!(
        acquired.is_ready(),
        "route discovery waited on the node-wide membership map"
    );
    let guards = match acquired {
        std::task::Poll::Ready(guards) => guards,
        _ => unreachable!(),
    };
    let mut expected = vec![old_room, new_room];
    expected.sort_unstable();
    assert_eq!(
        guards
            ._rooms
            .iter()
            .flatten()
            .map(|guard| guard._gate.key)
            .collect::<Vec<_>>(),
        expected
    );
}

/// #1467: retain idle lanes only while a room has published routes.
#[tokio::test]
async fn published_rooms_retain_idle_event_lanes_until_the_last_route_leaves() {
    let coordinator = InMemoryMessageCoordinator::new();
    let room = RoomId::new_v4();
    let players = [PlayerId::new_v4(), PlayerId::new_v4()];
    let mut receivers = Vec::new();
    for player in players {
        let (sender, receiver) = mpsc::channel(4);
        receivers.push(receiver);
        coordinator
            .register_local_client(
                player,
                Some(room),
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            )
            .await
            .unwrap();
    }
    for _ in 0..3 {
        drop(coordinator.lock_room_event_mutation(&room).await);
        assert_eq!(
            coordinator.room_event_sequencer.lane_count_for_test(),
            1,
            "an active room discarded its idle event lane"
        );
    }
    coordinator
        .unregister_local_client(&players[0])
        .await
        .unwrap();
    assert_eq!(coordinator.room_event_sequencer.lane_count_for_test(), 1);
    let held = coordinator.lock_room_event_mutation(&room).await;
    coordinator
        .unregister_local_client(&players[1])
        .await
        .unwrap();
    assert_eq!(
        coordinator.room_event_sequencer.lane_count_for_test(),
        1,
        "a live guard must preserve the lane through final route removal"
    );
    drop(held);
    assert_eq!(coordinator.room_event_sequencer.lane_count_for_test(), 0);
    for _ in 0..32 {
        let (sender, _receiver) = mpsc::channel(4);
        let next = RoomId::new_v4();
        coordinator
            .register_local_client(
                players[0],
                Some(next),
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            )
            .await
            .unwrap();
        assert_eq!(coordinator.room_event_sequencer.lane_count_for_test(), 1);
        coordinator
            .unregister_local_client(&players[0])
            .await
            .unwrap();
        assert_eq!(coordinator.room_event_sequencer.lane_count_for_test(), 0);
    }
}

/// Measure discovery and registration with unrelated rooms on the current thread.
#[tokio::test]
#[ignore = "manual routing scaling measurement"]
async fn route_change_scaling_measurement() {
    for count in [1_u128, 256, 4096] {
        let coordinator = InMemoryMessageCoordinator::new();
        let mut receivers = Vec::new();
        for index in 0..count {
            let (sender, receiver) = mpsc::channel(4);
            receivers.push(receiver);
            coordinator
                .register_local_client(
                    PlayerId::from_u128(index + 1),
                    Some(RoomId::from_u128(index + 10_000)),
                    ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
                )
                .await
                .unwrap();
        }
        let player = PlayerId::from_u128(1);
        let room = RoomId::from_u128(10_000);
        let started = tokio::time::Instant::now();
        for _ in 0..1000 {
            drop(
                coordinator
                    .lock_player_routing_write(player, Some(room))
                    .await,
            );
        }
        let discovery = started.elapsed();
        let (sender, _receiver) = mpsc::channel(4);
        let delivery = ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached());
        let started = tokio::time::Instant::now();
        for _ in 0..1000 {
            coordinator
                .register_local_client(player, Some(room), delivery.clone())
                .await
                .unwrap();
        }
        println!(
            "ROUTING_SCALING rooms={count} discovery={discovery:?} registration={:?}",
            started.elapsed()
        );
    }
}

/// #1466: every baseline seam must update the same exact reverse route index.
#[tokio::test]
async fn route_index_matches_membership_across_baselines_and_terminal_transitions() {
    let coordinator = InMemoryMessageCoordinator::new();
    let player = PlayerId::new_v4();
    let rooms = [RoomId::new_v4(), RoomId::new_v4()];
    let (sender, mut receiver) = mpsc::channel(32);
    let delivery = ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached());
    for step in 0..12 {
        let room = rooms[step % 2];
        match step % 4 {
            0 => coordinator
                .register_local_client(player, Some(room), delivery.clone())
                .await
                .unwrap(),
            1 => {
                assert_eq!(
                    coordinator
                        .register_local_client_with_initial_message(
                            player,
                            room,
                            delivery.clone(),
                            Box::new(|| Arc::new(ServerMessage::Pong))
                        )
                        .await
                        .unwrap(),
                    DeliveryOutcome::Delivered
                );
                let baseline = receiver.try_recv().unwrap();
                assert!(matches!(baseline.as_ref(), ServerMessage::Pong));
            }
            2 | 3 => {
                let result = if step % 4 == 2 {
                    coordinator
                        .register_local_client_with_initial_message_async(
                            player,
                            room,
                            delivery.clone(),
                            &|| true,
                            None,
                            None,
                            Box::new(|_| Box::pin(async { Ok(Arc::new(ServerMessage::Pong)) })),
                        )
                        .await
                } else {
                    coordinator
                        .register_local_spectator_with_initial_message_async(
                            player,
                            room,
                            delivery.clone(),
                            &|| true,
                            None,
                            None,
                            Box::new(|_| Box::pin(async { Ok(Arc::new(ServerMessage::Pong)) })),
                        )
                        .await
                };
                assert_eq!(result.unwrap(), DeliveryOutcome::Delivered);
                let baseline = receiver.try_recv().unwrap();
                assert!(matches!(baseline.as_ref(), ServerMessage::Pong));
            }
            _ => unreachable!(),
        }
        assert_eq!(
            coordinator.player_rooms.lock().unwrap().get(&player),
            Some(&room)
        );
        for candidate in rooms {
            let membership = coordinator.room_players.read().await;
            assert_eq!(
                membership
                    .get(&candidate)
                    .is_some_and(|members| members.contains(&player)),
                candidate == room,
                "step={step}"
            );
        }
        assert_eq!(coordinator.is_spectator_route(&player), step % 4 == 3);
        for failed in [false, true] {
            let outcome = coordinator
                .register_local_client_with_initial_message_async(
                    player,
                    rooms[(step + 1) % 2],
                    delivery.clone(),
                    &|| false,
                    None,
                    None,
                    Box::new(move |_| {
                        Box::pin(async move {
                            if failed {
                                anyhow::bail!("baseline failed");
                            }
                            Ok(Arc::new(ServerMessage::Pong))
                        })
                    }),
                )
                .await;
            if failed {
                assert!(outcome.is_err());
            } else {
                assert_eq!(outcome.unwrap(), DeliveryOutcome::Canceled);
            }
            assert_eq!(
                coordinator.player_rooms.lock().unwrap().get(&player),
                Some(&room)
            );
            assert_eq!(coordinator.is_spectator_route(&player), step % 4 == 3);
        }
    }
    let current_room = *coordinator
        .player_rooms
        .lock()
        .unwrap()
        .get(&player)
        .unwrap();
    let foreign_room = rooms
        .into_iter()
        .find(|room| *room != current_room)
        .unwrap();
    assert_eq!(
        coordinator
            .unroute_local_client_with_tail(player, foreign_room, Box::new(|| None))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        coordinator.player_rooms.lock().unwrap().get(&player),
        Some(&current_room)
    );
    assert_eq!(
        coordinator
            .unroute_local_client_with_tail(
                player,
                current_room,
                Box::new(|| Some((delivery.clone(), 7, 19)))
            )
            .await
            .unwrap(),
        Some((7, 19))
    );
    assert!(coordinator.player_rooms.lock().unwrap().is_empty());
    assert!(coordinator.room_players.read().await.is_empty());
    assert!(!coordinator.is_spectator_route(&player));
    coordinator
        .register_local_client(player, Some(current_room), delivery.clone())
        .await
        .unwrap();
    coordinator
        .unroute_local_client_with_tail(player, current_room, Box::new(|| None))
        .await
        .unwrap();
    assert!(coordinator.player_rooms.lock().unwrap().is_empty());
    coordinator
        .register_local_client(player, Some(current_room), delivery.clone())
        .await
        .unwrap();
    coordinator
        .register_local_client(player, None, delivery)
        .await
        .unwrap();
    assert!(coordinator.player_rooms.lock().unwrap().is_empty());
    coordinator.unregister_local_client(&player).await.unwrap();
    assert!(coordinator.local_clients.read().await.is_empty());
    assert_eq!(coordinator.room_event_sequencer.lane_count_for_test(), 0);
}

/// #1465/#1466: concurrent first routes for one identity must share one player gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_first_routes_publish_one_room_and_one_reverse_entry() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let player = PlayerId::new_v4();
    let rooms = [RoomId::new_v4(), RoomId::new_v4()];
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let mut tasks = Vec::new();
    let mut receivers = Vec::new();
    for room in rooms {
        let (sender, receiver) = mpsc::channel(4);
        receivers.push(receiver);
        let coordinator = coordinator.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            coordinator
                .register_local_client(
                    player,
                    Some(room),
                    ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
                )
                .await
                .unwrap();
        }));
    }
    barrier.wait().await;
    for task in tasks {
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }
    let current = *coordinator
        .player_rooms
        .lock()
        .unwrap()
        .get(&player)
        .unwrap();
    assert_eq!(coordinator.player_rooms.lock().unwrap().len(), 1);
    let membership = coordinator.room_players.read().await;
    assert_eq!(membership.len(), 1);
    assert_eq!(
        membership[&current],
        std::collections::HashSet::from([player])
    );
    drop(membership);
    assert_eq!(coordinator.room_event_sequencer.lane_count_for_test(), 1);
    coordinator.unregister_local_client(&player).await.unwrap();
    assert!(coordinator.player_rooms.lock().unwrap().is_empty());
    assert_eq!(coordinator.room_event_sequencer.lane_count_for_test(), 0);
}

/// #826/#1469: cancel a move after its first room fence, before its second.
#[tokio::test]
async fn canceled_two_room_route_move_releases_fences_without_changing_membership() {
    for old_is_first in [false, true] {
        let coordinator = InMemoryMessageCoordinator::new();
        let rooms = [RoomId::from_u128(100), RoomId::from_u128(200)];
        let old = rooms[usize::from(!old_is_first)];
        let target = rooms[usize::from(old_is_first)];
        let player = PlayerId::from_u128(1);
        let (sender, mut receiver) = mpsc::channel(4);
        let delivery = ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached());
        coordinator
            .register_local_client(player, Some(old), delivery.clone())
            .await
            .unwrap();
        let second = coordinator.room_routing_gates.read(rooms[1]).await;
        let mut moving =
            Box::pin(coordinator.register_local_client(player, Some(target), delivery));
        assert!(futures_util::poll!(&mut moving).is_pending());
        // Establish the exact partial-acquisition point without a timed wait.
        assert!(coordinator.room_routing_gates.try_read(rooms[0]).is_none());
        assert!(coordinator.player_routing_gates.try_read(player).is_none());
        assert!(coordinator
            .room_players
            .read()
            .await
            .get(&old)
            .unwrap()
            .contains(&player));
        assert!(!coordinator.room_players.read().await.contains_key(&target));
        drop(moving);
        drop(second);
        assert!(coordinator.room_routing_gates.try_read(rooms[0]).is_some());
        assert!(coordinator.room_routing_gates.try_read(rooms[1]).is_some());
        assert!(coordinator.player_routing_gates.try_read(player).is_some());
        coordinator
            .send_to_player_in_room(&player, &old, Arc::new(ServerMessage::Pong))
            .await
            .unwrap();
        let received = receiver
            .try_recv()
            .expect("old room still delivers after cancellation");
        assert!(matches!(received.as_ref(), ServerMessage::Pong));
        assert!(!coordinator
            .send_to_player_in_room(&player, &target, Arc::new(ServerMessage::Pong))
            .await
            .unwrap());
        coordinator.unregister_local_client(&player).await.unwrap();
        assert!(coordinator.player_rooms.lock().unwrap().is_empty());
        assert!(coordinator
            .room_routing_gates
            .inner
            .active
            .lock()
            .unwrap()
            .is_empty());
    }
}

/// #1553: a leased roster freezes seated routes and excludes nonplayers.
#[tokio::test]
async fn room_roster_lease_keeps_exact_seated_routes_until_drop() {
    let coordinator = InMemoryMessageCoordinator::new();
    let room = RoomId::new_v4();
    let other_room = RoomId::new_v4();
    let mut receivers = Vec::new();
    for (id, assigned) in [
        (1, Some(room)),
        (2, Some(room)),
        (3, Some(room)),
        (4, Some(other_room)),
        (5, None),
    ] {
        let (sender, receiver) = mpsc::channel(4);
        receivers.push(receiver);
        coordinator
            .register_local_client(
                PlayerId::from_u128(id),
                assigned,
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            )
            .await
            .unwrap();
    }
    coordinator.set_spectator_route(PlayerId::from_u128(3), true);
    let lease = coordinator.lease_room_routes(&room).await.unwrap();
    assert_eq!(
        lease.player_ids.as_deref(),
        Some([PlayerId::from_u128(1), PlayerId::from_u128(2)].as_slice())
    );
    let removed = PlayerId::from_u128(2);
    let mut removal = Box::pin(coordinator.unregister_local_client(&removed));
    assert!(futures_util::poll!(&mut removal).is_pending());
    drop(lease);
    tokio::time::timeout(Duration::from_secs(1), removal)
        .await
        .unwrap()
        .unwrap();
    let lease = coordinator.lease_room_routes(&room).await.unwrap();
    assert_eq!(
        lease.player_ids.as_deref(),
        Some([PlayerId::from_u128(1)].as_slice())
    );
    drop(lease);
    assert_eq!(
        coordinator
            .lease_room_routes(&RoomId::new_v4())
            .await
            .unwrap()
            .player_ids,
        Some(vec![])
    );
}

#[tokio::test(start_paused = true)]
async fn relay_order_readiness_survives_early_release_and_waiter_cancellation() {
    for case in ["release before poll", "two waiters", "cancel one waiter"] {
        let coordinator = InMemoryMessageCoordinator::new();
        let source = PlayerId::new_v4();
        let held = coordinator.relay_order_gates.try_write(source).unwrap();
        let mut first = coordinator.wait_for_relay_order(source);
        let mut second = coordinator.wait_for_relay_order(source);
        if case == "release before poll" {
            drop(held);
            tokio::time::timeout(Duration::from_secs(1), first)
                .await
                .expect("a release before the first poll must remain observable");
            drop(second);
        } else {
            assert!(futures_util::poll!(first.as_mut()).is_pending(), "{case}");
            assert!(futures_util::poll!(second.as_mut()).is_pending(), "{case}");
            if case == "cancel one waiter" {
                drop(first);
                drop(held);
                tokio::time::timeout(Duration::from_secs(1), second)
                    .await
                    .expect("canceling one waiter must not consume another waiter's wake");
            } else {
                drop(held);
                tokio::time::timeout(Duration::from_secs(1), async {
                    tokio::join!(first, second);
                })
                .await
                .expect("every registered waiter must observe the release");
            }
        }
        let available = coordinator.relay_order_gates.try_write(source);
        assert!(
            available.is_some(),
            "readiness must not retain the source gate: {case}"
        );
    }
}

/// #636: compare complete snapshot calls under the production routing locks.
#[tokio::test]
#[ignore = "isolated routed-roster profile"]
async fn routed_roster_filtering_profile() {
    for count in [2_u128, 16, 255] {
        for filtered in [false, true] {
            let coordinator = InMemoryMessageCoordinator::new();
            let room = RoomId::new_v4();
            let mut receivers = Vec::new();
            for index in 0..count {
                let player = PlayerId::from_u128(index + 1);
                let (sender, receiver) = mpsc::channel(1);
                receivers.push(receiver);
                coordinator
                    .register_local_client(
                        player,
                        Some(room),
                        ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
                    )
                    .await
                    .unwrap();
                if filtered && index % 2 == 0 {
                    coordinator.set_spectator_route(player, true);
                }
            }
            for duplicate_scan in [true, false, false, true] {
                let start = tokio::time::Instant::now();
                for _ in 0..10_000 {
                    let members = if duplicate_scan {
                        let _routing = coordinator.room_routing_gates.read(room).await;
                        let rooms = coordinator.room_players.read().await;
                        let clients = coordinator.local_clients.read().await;
                        let spectators = coordinator.spectator_routes.lock().unwrap();
                        let members = rooms
                            .get(&room)
                            .into_iter()
                            .flat_map(|members| members.iter().copied())
                            .filter(|player| {
                                clients.contains_key(player) && !spectators.contains(player)
                            });
                        let mut players = Vec::with_capacity(members.clone().count());
                        players.extend(members);
                        players.sort_unstable();
                        players
                    } else {
                        coordinator.routed_player_ids(&room).await.unwrap().unwrap()
                    };
                    assert_eq!(
                        members.len(),
                        usize::try_from(if filtered { count / 2 } else { count }).unwrap()
                    );
                    assert_eq!(members.capacity(), members.len());
                    std::hint::black_box(members);
                }
                println!("ROUTED_ROSTER duplicate_scan={duplicate_scan} calls=10000 candidates={count} filtered={filtered} elapsed_us={}", start.elapsed().as_micros());
            }
            std::hint::black_box(receivers);
        }
    }
}

/// #636: bounded routing snapshots visit each candidate once and allocate exact output.
#[test]
fn routed_snapshots_filter_once_with_exact_storage_and_large_input_fallback() {
    for size in [0, 1, 2, 16, 17, 254, 255, 256, 1024] {
        let members: std::collections::HashSet<_> =
            (0..size).map(|id| PlayerId::from_u128(id + 1)).collect();
        for retained_modulus in [1, 2, 3, u128::MAX] {
            let visits = std::cell::Cell::new(0);
            let actual =
                InMemoryMessageCoordinator::routed_player_snapshot(Some(&members), |player| {
                    visits.set(visits.get() + 1);
                    player.as_u128() % retained_modulus == 0
                });
            let mut expected: Vec<_> = members
                .iter()
                .copied()
                .filter(|player| player.as_u128() % retained_modulus == 0)
                .collect();
            expected.sort_unstable();
            assert_eq!(actual, expected, "size={size} modulus={retained_modulus}");
            assert_eq!(actual.capacity(), actual.len());
            if size <= 255 {
                assert_eq!(visits.get(), members.len());
            }
        }
    }
    assert!(
        InMemoryMessageCoordinator::routed_player_snapshot(None, |_| panic!("no candidate"))
            .is_empty()
    );
}

/// #636: a two-phase P2P publication reads each routing role snapshot once.
#[tokio::test]
async fn room_plan_publication_bounds_role_snapshot_locking() {
    let mut profiles = Vec::new();
    for count in [2_u128, 16, 255] {
        let coordinator = InMemoryMessageCoordinator::new();
        let room = RoomId::new_v4();
        let members: Vec<_> = (1..=count).map(PlayerId::from_u128).collect();
        let mut receivers = Vec::new();
        for &player in &members {
            let (sender, receiver) = mpsc::channel(4);
            receivers.push(receiver);
            coordinator
                .register_local_client(
                    player,
                    Some(room),
                    ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
                )
                .await
                .unwrap();
        }
        let first = Arc::new(ServerMessage::Pong);
        let second = Arc::new(ServerMessage::Pong);
        let batches = members
            .iter()
            .map(|&player| {
                RoomRecipientMessages::in_order(player, vec![first.clone(), second.clone()])
            })
            .collect();
        let before = coordinator.spectator_route_reads.load(Ordering::Relaxed);
        let result = coordinator
            .commit_room_messages_if_members_with_hook(
                &room,
                &members,
                batches,
                vec![],
                Box::new(|| Box::pin(async { Ok(true) })),
                Box::new(|failed| {
                    assert_eq!(failed, 0);
                    true
                }),
            )
            .await
            .unwrap();
        let reads = coordinator.spectator_route_reads.load(Ordering::Relaxed) - before;
        println!("PLAN_ROLE_SNAPSHOTS members={count} reads={reads}");
        assert_eq!(result, RoomMessageTransactionOutcome::Committed);
        for receiver in &mut receivers {
            assert!(Arc::ptr_eq(&receiver.try_recv().unwrap(), &first));
            assert!(Arc::ptr_eq(&receiver.try_recv().unwrap(), &second));
            let tail = receiver.try_recv();
            assert!(matches!(tail, Err(mpsc::error::TryRecvError::Empty)));
        }
        profiles.push((count, reads));
    }
    assert!(
        profiles.iter().all(|(_, reads)| *reads <= 2),
        "publication must share role snapshots across all recipients and phases: {profiles:?}"
    );
}
