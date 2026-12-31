use serde_json::json;

use super::*;

/// #636: an idle connection's shared queue state stays small. The production
/// `SharedQueue` was 784 bytes before the rare state became lazy or boxed; the
/// test build adds test-only atomics, pause state, and two mutexes. Linux
/// measures 528 bytes by default and 536 with all features; Windows stays
/// under the same 552-byte ceiling. The struct embeds seven `std::sync::Mutex`
/// values (five direct, two inside Tokio `Notify`); each costs 8 extra bytes
/// on macOS, where the all-feature test build measures 592 bytes. The ceiling
/// keeps 24 bytes of layout slack above the measured size on each platform.
#[test]
fn shared_queue_state_stays_small() {
    let size = std::mem::size_of::<SharedQueue>();
    println!("SHARED_QUEUE_BYTES={size}");
    let mutex_overhead = std::mem::size_of::<std::sync::Mutex<()>>().saturating_sub(8);
    let ceiling = 552 + 7 * mutex_overhead;
    assert!(
        size <= ceiling,
        "SharedQueue grew to {size} bytes (ceiling {ceiling}); keep rare queue state lazy or boxed"
    );
}

/// #2057: only a compact recipient with at least one codec reads codec
/// profiles.
#[test]
fn only_a_compact_recipient_with_a_codec_reads_codecs() {
    let compact = RecipientWireProfile::compact(GameDataEncoding::MessagePack);
    assert!(!compact.reads_codecs());
    let codecs = RecipientWireProfile {
        codecs: GameDataCodecSet::all(),
        ..compact
    };
    assert!(codecs.reads_codecs());
    assert!(!RecipientWireProfile {
        compact: false,
        ..codecs
    }
    .reads_codecs());
}

fn message(id: u64) -> Arc<ServerMessage> {
    Arc::new(ServerMessage::Error {
        message: id.to_string(),
        error_code: None,
    })
}

fn relay_stats() -> Arc<ServerMessage> {
    Arc::new(ServerMessage::RelayStats {
        interval_ms: 1_000,
        sent_to_you: 0,
        dropped_for_you: 0,
        backpressure_events: 0,
    })
}

#[tokio::test]
async fn zero_capacities_are_normalized_to_one_slot_per_lane() {
    let (tx, mut rx) = channel(0, 0);
    assert_eq!(rx.shared.state().data_capacity, 1);
    assert_eq!(rx.shared.state().control_capacity, 1);

    tx.try_enqueue_control(message(1)).unwrap();
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);

    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 1))
        .unwrap();
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
}

#[test]
fn counter_underflow_is_contained_at_zero() {
    let mut counter = 0;
    decrement_counter(&mut counter, "test_counter");
    assert_eq!(counter, 0);
}

fn data(id: u64, class: DeliveryClass, key: Option<u32>, seq: u64) -> OutboundData {
    data_with_epoch(id, class, key, 1, seq)
}

fn data_with_epoch(
    id: u64,
    class: DeliveryClass,
    key: Option<u32>,
    epoch: u32,
    seq: u64,
) -> OutboundData {
    data_for(id, class, key, epoch, seq, 1, 2)
}

/// Generalizes [`data_with_epoch`] so negative-composition tests can vary
/// the stream owner and room independently of the queue under test.
fn data_for(
    id: u64,
    class: DeliveryClass,
    key: Option<u32>,
    epoch: u32,
    seq: u64,
    from_player: u128,
    room_id: u128,
) -> OutboundData {
    OutboundData::new(
        Arc::new(ServerMessage::GameData {
            from_player: PlayerId::from_u128(from_player),
            data: json!({ "id": id }),
            seq: Some(seq),
            epoch: Some(epoch),
            class: Some(class),
            key,
            sender_index: None,
        }),
        DataDeliveryMetadata {
            class,
            key,
            from_player: PlayerId::from_u128(from_player),
            room_id: RoomId::from_u128(room_id),
            epoch,
            seq,
        },
    )
}

fn message_id(queued: &QueuedOutbound) -> u64 {
    match &queued.payload {
        OutboundPayload::Message(message) => match message.as_ref() {
            ServerMessage::Error { message, .. } => message.parse().unwrap(),
            ServerMessage::GameData { data, .. } => data["id"].as_u64().unwrap(),
            other => panic!("unexpected message: {other:?}"),
        },
        OutboundPayload::Data(delivery) => match delivery.message() {
            ServerMessage::GameData { data, .. } => data["id"].as_u64().unwrap(),
            other => panic!("unexpected data message: {other:?}"),
        },
        OutboundPayload::DeliveryReport(_) => panic!("expected message"),
    }
}

fn report(queued: QueuedOutbound) -> DeliveryReportPayload {
    match queued.payload {
        OutboundPayload::DeliveryReport(report) => *report,
        other => panic!("expected report, got {other:?}"),
    }
}

/// Drains a closed queue to its terminal `None`, collecting every payload
/// (data, controls, barriers, and reports) in pop order.
async fn drain_to_end(rx: &mut OutboundReceiver) -> Vec<QueuedOutbound> {
    let mut items = Vec::new();
    while let Some(item) = rx.recv().await.unwrap() {
        items.push(item);
    }
    items
}

#[tokio::test]
async fn pre_v3_uses_one_fifo_and_backpressures_every_class() {
    let (tx, mut rx) = channel(2, 1);
    tx.try_enqueue_control(message(1)).unwrap();
    tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(7), 1))
        .unwrap();
    assert!(matches!(
        tx.try_enqueue_control(message(3)),
        Err(TryEnqueueError::Full(_, _))
    ));
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
}

#[test]
fn receiver_retains_negotiated_projection_after_registration_sender_drops() {
    let (tx, rx) = channel(1, 1);
    tx.set_protocol_version(3);
    tx.set_game_data_format(GameDataEncoding::MessagePack);
    drop(tx);

    assert!(rx.supports_v3());
    assert_eq!(rx.game_data_format(), GameDataEncoding::MessagePack);
}

#[tokio::test]
async fn v3_control_is_strictly_prioritized_over_data() {
    let (tx, mut rx) = channel(4, 2);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
        .unwrap();
    tx.try_enqueue_control(message(9)).unwrap();
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 9);
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
}

fn binary_data(id: u8, encoding: GameDataEncoding, seq: u64) -> OutboundData {
    let from_player = PlayerId::from_u128(1);
    OutboundData::new(
        Arc::new(ServerMessage::GameDataBinary {
            from_player,
            encoding,
            payload: bytes::Bytes::from(vec![id]),
            seq: Some(seq),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        }),
        DataDeliveryMetadata {
            class: DeliveryClass::Reliable,
            key: None,
            from_player,
            room_id: RoomId::from_u128(2),
            epoch: 1,
            seq,
        },
    )
}

/// Reliable game data on the shared relay carrier, which the queue keeps
/// as an `OutboundPayload::Data` item.
fn relay_data(id: u64, seq: u64) -> OutboundData {
    let plain = data(id, DeliveryClass::Reliable, None, seq);
    let delivery = DeliveryMessage::shared_relay(Arc::new(plain.delivery.message().clone()));
    assert!(
        delivery.relay_frame_cache().is_some(),
        "game data must get a relay frame cache"
    );
    OutboundData::from_delivery(delivery, plain.metadata)
}

/// Everything that identifies a popped item, except its enqueue time.
fn describe(item: &QueuedOutbound) -> String {
    let payload = match &item.payload {
        OutboundPayload::Message(message) => format!("message {message:?}"),
        OutboundPayload::Data(delivery) => format!("data {:?}", delivery.message()),
        OutboundPayload::DeliveryReport(report) => format!("report {report:?}"),
    };
    format!(
        "{payload} class={:?} generation={} barrier={}",
        item.class(),
        item.generation,
        item.transition_barrier
    )
}

/// One queue script for the coalesced-pop order table.
struct CoalescibleCase {
    context: &'static str,
    recipient_format: GameDataEncoding,
    script: fn(&OutboundSender),
    /// Length of each coalesced run. A run ends at an item that cannot
    /// join a coalesced write, or at the end of the queue.
    runs: &'static [usize],
}

fn coalescible_cases() -> [CoalescibleCase; 9] {
    fn v3_reliable_run(tx: &OutboundSender) {
        tx.set_protocol_version(3);
        for seq in 1..=3 {
            tx.try_enqueue_data(data(seq, DeliveryClass::Reliable, None, seq))
                .unwrap();
        }
    }
    fn v3_relay_carriers(tx: &OutboundSender) {
        tx.set_protocol_version(3);
        tx.try_enqueue_data(relay_data(1, 1)).unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
            .unwrap();
        tx.try_enqueue_data(relay_data(3, 3)).unwrap();
    }
    fn v3_control_overtakes_data(tx: &OutboundSender) {
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
            .unwrap();
        tx.try_enqueue_control(message(9)).unwrap();
    }
    fn v3_report_heads_the_queue(tx: &OutboundSender) {
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(7), 2))
            .unwrap();
        tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(7), 3))
            .unwrap();
    }
    fn v3_generation_barrier(tx: &OutboundSender) {
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .unwrap();
        tx.try_enqueue_data(data(3, DeliveryClass::Reliable, None, 3))
            .unwrap();
    }
    fn v3_mixed_carriers(tx: &OutboundSender) {
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_data(binary_data(2, GameDataEncoding::MessagePack, 2))
            .unwrap();
        tx.try_enqueue_data(data(3, DeliveryClass::Reliable, None, 3))
            .unwrap();
    }
    fn v2_fifo(tx: &OutboundSender) {
        tx.try_enqueue_control(message(1)).unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
            .unwrap();
        tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(7), 3))
            .unwrap();
        tx.try_enqueue_control(message(4)).unwrap();
        tx.try_enqueue_data(data(5, DeliveryClass::Volatile, None, 5))
            .unwrap();
    }
    fn legacy_prefix_before_v3_control(tx: &OutboundSender) {
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
            .unwrap();
        tx.set_protocol_version(3);
        tx.try_enqueue_control(message(9)).unwrap();
        tx.try_enqueue_data(data(3, DeliveryClass::Reliable, None, 3))
            .unwrap();
    }
    [
        CoalescibleCase {
            context: "v3 reliable data coalesces to the end of the queue",
            recipient_format: GameDataEncoding::Json,
            script: v3_reliable_run,
            runs: &[3],
        },
        CoalescibleCase {
            context: "shared relay carriers coalesce like plain data",
            recipient_format: GameDataEncoding::Json,
            script: v3_relay_carriers,
            runs: &[3],
        },
        CoalescibleCase {
            context: "v3 control is written alone before older data",
            recipient_format: GameDataEncoding::Json,
            script: v3_control_overtakes_data,
            runs: &[0, 2],
        },
        CoalescibleCase {
            context: "a queued delivery report is never coalesced",
            recipient_format: GameDataEncoding::Json,
            script: v3_report_heads_the_queue,
            runs: &[0, 2],
        },
        CoalescibleCase {
            context: "a run stops at the generation barrier",
            recipient_format: GameDataEncoding::Json,
            script: v3_generation_barrier,
            runs: &[1, 1],
        },
        CoalescibleCase {
            context: "binary data in another format ends the run",
            recipient_format: GameDataEncoding::Json,
            script: v3_mixed_carriers,
            runs: &[1, 1],
        },
        CoalescibleCase {
            context: "binary data in the recipient format joins the run",
            recipient_format: GameDataEncoding::MessagePack,
            script: v3_mixed_carriers,
            runs: &[3],
        },
        CoalescibleCase {
            context: "pre-v3 FIFO coalesces only data between controls",
            recipient_format: GameDataEncoding::Json,
            script: v2_fifo,
            runs: &[0, 2, 1],
        },
        CoalescibleCase {
            context: "the legacy prefix drains before v3 priority control",
            recipient_format: GameDataEncoding::Json,
            script: legacy_prefix_before_v3_control,
            runs: &[2, 1],
        },
    ]
}

/// A coalesced run takes exactly the items `try_recv` would return next,
/// in the same order, and stops only at an item it cannot take. Draining
/// with coalesced runs plus one `try_recv` between them gives the same
/// sequence as draining with `try_recv` alone.
#[tokio::test]
async fn coalesced_runs_keep_the_unbatched_order() {
    for case in coalescible_cases() {
        let context = case.context;
        let (tx, mut unbatched) = channel(8, 8);
        (case.script)(&tx);
        drop(tx);
        let mut expected = Vec::new();
        loop {
            match unbatched.try_recv() {
                Ok(item) => expected.push(describe(&item)),
                Err(TryReceiveError::Disconnected) => break,
                Err(error) => panic!("{context}: unbatched drain failed: {error:?}"),
            }
        }

        let (tx, mut coalesced) = channel(8, 8);
        (case.script)(&tx);
        drop(tx);
        let mut observed = Vec::new();
        let mut runs = Vec::new();
        loop {
            let mut run = 0;
            while let Some(item) = coalesced
                .try_recv_coalescible(case.recipient_format)
                .unwrap_or_else(|error| panic!("{context}: coalesced pop failed: {error:?}"))
            {
                observed.push(describe(&item));
                run += 1;
            }
            runs.push(run);
            match coalesced.try_recv() {
                Ok(item) => {
                    assert!(
                        !item.is_coalescible(case.recipient_format),
                        "{context}: a run stopped before an item it can take: {}",
                        describe(&item)
                    );
                    observed.push(describe(&item));
                }
                Err(TryReceiveError::Disconnected) => break,
                Err(error) => panic!("{context}: unbatched pop failed: {error:?}"),
            }
        }
        assert_eq!(observed, expected, "{context}: pop order");
        assert_eq!(runs, case.runs, "{context}: coalesced run lengths");
    }
}

/// A coalesced pop releases the same queue state as `try_recv`: the
/// reliable deadline head moves to the next reliable row, and a producer
/// parked on the full data lane wakes and takes the free slot.
#[tokio::test(start_paused = true)]
async fn coalesced_pop_releases_capacity_and_reliable_age() {
    let (tx, rx) = channel(2, 2);
    tx.set_protocol_version(3);
    let first_at = Instant::now();
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    tokio::time::advance(Duration::from_millis(5)).await;
    let second_at = Instant::now();
    tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
        .unwrap();
    assert!(matches!(
        tx.try_enqueue_data(data(3, DeliveryClass::Reliable, None, 3)),
        Err(TryEnqueueError::Full(_, _))
    ));
    assert_eq!(rx.oldest_reliable_enqueued_at(), Some(first_at));
    // A scoped producer for the room in `data` parks on the full lane.
    rx.shared.state().active_room = Some(RoomId::from_u128(2));
    let mut parked = Box::pin(tx.enqueue_data_scoped(data(3, DeliveryClass::Reliable, None, 3), 0));
    assert!(
        futures_util::poll!(parked.as_mut()).is_pending(),
        "the full data lane parks the producer"
    );

    let popped = rx
        .try_recv_coalescible(GameDataEncoding::Json)
        .unwrap()
        .expect("reliable game data is coalescible");
    assert_eq!(message_id(&popped), 1);
    assert_eq!(
        rx.oldest_reliable_enqueued_at(),
        Some(second_at),
        "the reliable deadline head moves to the next reliable row"
    );
    let outcome = tokio::time::timeout(Duration::from_secs(1), parked)
        .await
        .expect("the coalesced pop wakes the parked producer")
        .expect("the woken producer enqueues");
    assert!(outcome.enqueued);
}

/// A producer-side accountability breach stops the coalesced pop, as it
/// stops `try_recv`, and leaves the queued data in place.
#[tokio::test]
async fn coalesced_pop_refuses_after_an_accountability_breach() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    let state = tx.shared.state();
    assert!(matches!(
        tx.fail_accountability(state, data(2, DeliveryClass::Latest, Some(7), 2)),
        Err(TryEnqueueError::AccountabilityUnavailable(_))
    ));

    let coalesced = rx.try_recv_coalescible(GameDataEncoding::Json);
    assert!(
        matches!(coalesced, Err(TryReceiveError::AccountabilityFailed)),
        "the breach must stop the coalesced pop: {coalesced:?}"
    );
    let unbatched = rx.try_recv();
    assert!(
        matches!(unbatched, Err(TryReceiveError::AccountabilityFailed)),
        "the breach must stop the unbatched pop: {unbatched:?}"
    );
    assert_eq!(rx.len(), 1, "a refused pop leaves the data queued");
}

/// One batch count equals one `record_written` call per frame, in both the
/// queue counters and the server metrics.
#[test]
fn batch_written_counts_equal_per_frame_counts() {
    let per_frame_metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let batch_metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let (_per_frame_tx, per_frame) = channel_with_metrics(1, 1, Arc::clone(&per_frame_metrics));
    let (_batch_tx, batch) = channel_with_metrics(1, 1, Arc::clone(&batch_metrics));

    for _ in 0..3 {
        per_frame.record_written(DeliveryClass::Reliable);
    }
    for _ in 0..2 {
        per_frame.record_written(DeliveryClass::Volatile);
    }
    batch.record_written_by_class([3, 0, 2]);

    let counters = batch.shared.state().delivery_counters();
    assert_eq!(counters, per_frame.shared.state().delivery_counters());
    assert_eq!(
        (
            counters.reliable.delivered,
            counters.latest.delivered,
            counters.volatile.delivered
        ),
        (3, 0, 2)
    );
    let by_class = batch_metrics.delivery_metrics_by_class();
    assert_eq!(by_class, per_frame_metrics.delivery_metrics_by_class());
    assert_eq!(
        (
            by_class.reliable.delivered,
            by_class.latest.delivered,
            by_class.volatile.delivered
        ),
        (3, 0, 2)
    );
}

#[tokio::test]
async fn transition_fence_orders_old_data_before_new_generation_control() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
        .unwrap();
    tx.try_enqueue_control_scoped(message(2), None, 1).unwrap();

    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
    assert!(matches!(
        rx.recv().await.unwrap().unwrap().payload,
        OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::RoomLeft)
    ));
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
}

#[tokio::test]
async fn drained_control_lanes_release_their_capacity() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
        .unwrap();
    tx.try_enqueue_control_scoped(message(2), None, 1).unwrap();
    {
        let state = rx.shared.state();
        assert!(state.barriers.capacity() > 0, "the transition is queued");
        assert!(state.control.capacity() > 0, "the control is queued");
    }
    // The barrier lane releases its capacity when the barrier is
    // received, not when a later control row drains.
    let mut barrier_received = false;
    for _ in 0..3 {
        let item = rx.recv().await.unwrap().unwrap();
        if matches!(
            &item.payload,
            OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::RoomLeft)
        ) {
            let state = rx.shared.state();
            assert_eq!(
                state.barriers.capacity(),
                0,
                "a drained barrier lane keeps capacity"
            );
            assert_eq!(state.control.len(), 1, "the control is still queued");
            barrier_received = true;
        }
    }
    assert!(barrier_received, "the transition was received");
    {
        let state = rx.shared.state();
        assert_eq!(
            state.control.capacity(),
            0,
            "a drained control lane keeps capacity"
        );
        assert!(
            state.data.capacity() > 0,
            "the data lane keeps its capacity for the next delivery"
        );
    }

    // The control-only receive path releases the lane too.
    tx.try_enqueue_control(message(3)).unwrap();
    assert!(rx.shared.state().control.capacity() > 0);
    assert_eq!(message_id(&rx.try_recv_control().unwrap().unwrap()), 3);
    assert_eq!(rx.shared.state().control.capacity(), 0);
}

#[tokio::test]
async fn correlated_success_transitions_advance_scope_and_fence_generations() {
    let wrong_room = RoomId::from_u128(4);
    let cases = correlated_transition_cases();
    let initial_room_transition = Arc::clone(&cases[0].1);

    for (context, transition, target_room) in cases {
        assert_eq!(
            transition_target(transition.as_ref()),
            Some(target_room),
            "{context}: transition target"
        );

        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_transition(Arc::clone(&initial_room_transition), 1)
            .unwrap();
        assert!(
            matches!(
                rx.recv().await.unwrap().unwrap().payload,
                OutboundPayload::Message(message)
                    if Arc::ptr_eq(&message, &initial_room_transition)
            ),
            "{context}: setup room transition"
        );
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_transition(Arc::clone(&transition), 2)
            .unwrap();

        assert_eq!(
            tx.try_enqueue_control_scoped(message(90), target_room, 1)
                .unwrap(),
            EnqueueOutcome::CANCELED,
            "{context}: old generation must be stale"
        );
        assert_eq!(
            tx.try_enqueue_data_scoped(data(91, DeliveryClass::Reliable, None, 91), 1)
                .unwrap(),
            EnqueueOutcome::CANCELED,
            "{context}: old-generation data must be stale"
        );
        let rejected_room = target_room.map_or(RoomId::from_u128(2), |_| wrong_room);
        assert_eq!(
            tx.try_enqueue_control_scoped(message(92), Some(rejected_room), 2)
                .unwrap(),
            EnqueueOutcome::CANCELED,
            "{context}: wrong room must be stale"
        );
        assert_eq!(
            tx.try_enqueue_control_scoped(message(2), target_room, 2)
                .unwrap(),
            EnqueueOutcome::ENQUEUED,
            "{context}: current control scope"
        );

        let current_data = tx
            .try_enqueue_data_scoped(data(3, DeliveryClass::Reliable, None, 2), 2)
            .unwrap();
        assert_eq!(
            current_data,
            if target_room.is_some() {
                EnqueueOutcome::ENQUEUED
            } else {
                EnqueueOutcome::CANCELED
            },
            "{context}: current data scope"
        );

        assert_eq!(
            message_id(&rx.recv().await.unwrap().unwrap()),
            1,
            "{context}: old data precedes transition"
        );
        assert!(
            matches!(
                rx.recv().await.unwrap().unwrap().payload,
                OutboundPayload::Message(message) if Arc::ptr_eq(&message, &transition)
            ),
            "{context}: transition barrier follows old data"
        );
        assert_eq!(
            message_id(&rx.recv().await.unwrap().unwrap()),
            2,
            "{context}: current control follows transition"
        );
        if target_room.is_some() {
            assert_eq!(
                message_id(&rx.recv().await.unwrap().unwrap()),
                3,
                "{context}: current-room data follows transition"
            );
        }
    }
}

#[test]
fn correlated_failure_does_not_advance_scope_or_generation() {
    let (tx, _rx) = channel(4, 4);
    tx.set_protocol_version(3);
    let initial_room_transition = Arc::clone(&correlated_transition_cases()[0].1);
    tx.try_enqueue_transition(initial_room_transition, 1)
        .unwrap();

    let failure = Arc::new(ServerMessage::room_operation_failed(
        uuid::Uuid::from_u128(9),
        "rejected",
        None,
    ));
    assert_eq!(transition_target(failure.as_ref()), None);
    assert!(matches!(
        tx.try_enqueue_transition(failure, 2),
        Err(TryEnqueueError::InvalidMetadata(_))
    ));
    assert_eq!(
        tx.try_enqueue_data_scoped(data(1, DeliveryClass::Reliable, None, 1), 1)
            .unwrap(),
        EnqueueOutcome::ENQUEUED
    );
    assert_eq!(
        tx.try_enqueue_data_scoped(data(2, DeliveryClass::Reliable, None, 2), 2)
            .unwrap(),
        EnqueueOutcome::CANCELED
    );
}

#[test]
fn stale_generation_is_canceled_even_after_same_scope_transition() {
    let (tx, _rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
        .unwrap();
    assert_eq!(
        tx.try_enqueue_control_scoped(message(9), None, 0).unwrap(),
        EnqueueOutcome::CANCELED
    );
    assert_eq!(
        tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .unwrap(),
        EnqueueOutcome::CANCELED
    );
}

#[tokio::test(start_paused = true)]
async fn fresh_control_cannot_hide_old_data_sojourn_age() {
    let (tx, mut rx) = channel(2, 2);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    let data_enqueued_at = rx.oldest_enqueued_at().unwrap();

    for id in 2..=4 {
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        tx.try_enqueue_control(message(id)).unwrap();
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), id);
        assert_eq!(rx.oldest_enqueued_at(), Some(data_enqueued_at));
    }
    assert_eq!(
        data_enqueued_at.elapsed(),
        std::time::Duration::from_secs(3)
    );
}

#[tokio::test(start_paused = true)]
async fn fresh_control_cannot_hide_overtaken_report_sojourn_age() {
    let (tx, mut rx) = channel(1, 2);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    let dropped = tx
        .try_enqueue_data(data(2, DeliveryClass::Volatile, None, 2))
        .unwrap();
    assert_eq!(
        dropped,
        EnqueueOutcome {
            enqueued: false,
            losses: 1
        }
    );
    let report_enqueued_at = rx.oldest_enqueued_at().unwrap();

    // A report remains at the control-lane tail so later control can be
    // delivered first, and the in-place refills never re-stamp it: its
    // original timestamp stays the oldest-resident observation no matter
    // how often that slot is refilled. (The writer expires the carrier's
    // own write by progress rather than by this age, so a healthy
    // recipient is not evicted for the server's own parking.)
    for id in 3..=5 {
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        tx.try_enqueue_control(message(id)).unwrap();
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), id);
        assert_eq!(rx.oldest_enqueued_at(), Some(report_enqueued_at));
    }

    let report = rx.recv().await.unwrap().unwrap();
    assert!(matches!(report.payload, OutboundPayload::DeliveryReport(_)));
    assert_eq!(report.enqueued_at, report_enqueued_at);
    assert_eq!(
        report_enqueued_at.elapsed(),
        std::time::Duration::from_secs(3)
    );
}

#[tokio::test(start_paused = true)]
async fn batching_wait_keeps_latest_data_coalescible() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
        .unwrap();

    let waiter = tokio::spawn(async move {
        let report = rx
            .recv_batched(4, std::time::Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();
        let successor = rx
            .recv_batched(4, std::time::Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();
        (report, successor)
    });
    tokio::task::yield_now().await;

    tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(10), 2))
        .unwrap();
    tokio::time::advance(std::time::Duration::from_secs(10)).await;

    let (gap, successor) = waiter.await.unwrap();
    assert_eq!(report(gap).gaps[0].from_seq, 1);
    assert_eq!(message_id(&successor), 2);
}

// #1155: draining a full lane must not rescan its tail on every pop.
#[tokio::test(start_paused = true)]
async fn batching_phase_work_is_linear_in_queued_rows() {
    // The visit count is exact at each depth, so Miri uses a shallow queue.
    const DEPTH: usize = if cfg!(miri) { 128 } else { 1_024 };
    for (mode, fixed_class) in [
        ("reliable", Some(DeliveryClass::Reliable)),
        ("volatile", Some(DeliveryClass::Volatile)),
        ("latest", Some(DeliveryClass::Latest)),
        ("mixed", None),
    ] {
        let (tx, mut rx) = channel(DEPTH, 4);
        tx.set_protocol_version(3);
        let depth = u64::try_from(DEPTH).unwrap();
        let class_for = |seq| {
            fixed_class.unwrap_or_else(|| {
                if (seq - 1) % 32 == 0 {
                    DeliveryClass::Latest
                } else if seq % 2 == 0 {
                    DeliveryClass::Reliable
                } else {
                    DeliveryClass::Volatile
                }
            })
        };
        for seq in 1..=depth {
            let class = class_for(seq);
            let key = (class == DeliveryClass::Latest).then_some(u32::try_from(seq).unwrap());
            tx.try_enqueue_data(data(seq, class, key, seq)).unwrap();
        }
        let started = Instant::now();
        for seq in 1..=depth {
            if seq % 17 == 0 {
                tx.try_enqueue_control(message(depth + seq)).unwrap();
                let control = rx.recv_batched(32, Duration::ZERO).await.unwrap().unwrap();
                assert!(control.is_control());
                assert_eq!(message_id(&control), depth + seq);
            }
            let item = rx.recv_batched(32, Duration::ZERO).await.unwrap().unwrap();
            assert_eq!(message_id(&item), seq);
            assert_eq!(item.class(), Some(class_for(seq)));
        }
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(rx.len(), 0);
        let budget = if matches!(
            fixed_class,
            Some(DeliveryClass::Reliable | DeliveryClass::Volatile)
        ) {
            0
        } else {
            DEPTH
        };
        assert!(
            rx.batch_phase_visits <= budget,
            "{mode}: {} phase visits exceed {budget} for {DEPTH} rows",
            rx.batch_phase_visits
        );
    }
}

#[tokio::test(start_paused = true)]
async fn batching_depth_threshold_stops_at_the_generation_barrier() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(1), 1))
        .unwrap();
    tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
        .unwrap();
    for seq in [2, 3] {
        tx.try_enqueue_data(data(seq, DeliveryClass::Reliable, None, seq))
            .unwrap();
    }
    let interval = Duration::from_millis(16);
    let mut first = Box::pin(rx.recv_batched(2, interval));
    assert!(
        futures_util::poll!(first.as_mut()).is_pending(),
        "future-generation rows cannot complete the current Latest batch"
    );
    tokio::time::advance(interval).await;
    assert_eq!(message_id(&first.await.unwrap().unwrap()), 1);
    let barrier = rx.recv_batched(2, interval).await.unwrap().unwrap();
    assert!(matches!(barrier.payload, OutboundPayload::Message(message)
            if matches!(message.as_ref(), ServerMessage::RoomLeft)));
    let after_barrier = Instant::now();
    for seq in [2, 3] {
        assert_eq!(
            message_id(&rx.recv_batched(2, interval).await.unwrap().unwrap()),
            seq
        );
    }
    assert_eq!(after_barrier.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn unrepresentable_batch_deadline_waits_for_queue_progress() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
        .expect("enqueue first latest value");

    let mut waiter = std::pin::pin!(rx.recv_batched(2, std::time::Duration::MAX));
    assert!(
        futures_util::poll!(waiter.as_mut()).is_pending(),
        "an overflowing coalesce deadline must not flush immediately"
    );

    tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(11), 2))
        .expect("enqueue enough data to complete the batch");
    let released = waiter
        .await
        .expect("queue remains healthy")
        .expect("batch threshold releases an item");
    assert_eq!(message_id(&released), 1);
}

#[tokio::test(start_paused = true)]
async fn unrepresentable_batch_deadline_drains_after_last_sender_drops() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
        .expect("enqueue final latest value");

    let mut receive = Box::pin(rx.recv_batched(2, std::time::Duration::MAX));
    assert!(
        futures_util::poll!(receive.as_mut()).is_pending(),
        "an open producer keeps coalescing active"
    );
    drop(tx);
    let item = receive
        .await
        .expect("queue remains healthy")
        .expect("last-sender wake releases buffered data");
    assert_eq!(message_id(&item), 1);
    assert!(rx
        .recv_batched(2, std::time::Duration::MAX)
        .await
        .expect("queue reaches clean EOF")
        .is_none());
}

#[tokio::test(start_paused = true)]
async fn unrepresentable_batch_deadline_drains_after_receiver_closes() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
        .expect("enqueue final latest value");

    rx.close();
    let item = rx
        .recv_batched(2, std::time::Duration::MAX)
        .await
        .expect("queue remains healthy")
        .expect("receiver close releases buffered data");
    assert_eq!(message_id(&item), 1);
    assert!(rx
        .recv_batched(2, std::time::Duration::MAX)
        .await
        .expect("queue reaches clean EOF")
        .is_none());
}

#[tokio::test(start_paused = true)]
async fn pre_v3_data_never_arms_latest_coalescing_deadline() {
    let (tx, mut rx) = channel(4, 4);
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
        .expect("enqueue pre-v3 data");

    let item = rx
        .recv_batched(2, std::time::Duration::MAX)
        .await
        .expect("queue remains healthy")
        .expect("pre-v3 data releases immediately as reliable FIFO");
    assert_eq!(item.class(), Some(DeliveryClass::Reliable));
    assert_eq!(message_id(&item), 1);
    drop(tx);
    assert!(rx
        .recv_batched(2, std::time::Duration::MAX)
        .await
        .expect("pre-v3 queue reaches clean EOF")
        .is_none());
}

/// The compatibility lane releases every row immediately under the batched
/// reader too: a class-less transition barrier crosses the generation fence
/// without ever arming a coalescing window (asserted via the receiver's
/// private counter), so the next phase's scoped row follows it out
/// untouched (#444).
#[tokio::test(start_paused = true)]
async fn pre_v3_batched_pop_crosses_transition_barrier_and_releases_rows_immediately() {
    let (tx, mut rx) = channel(4, 4);
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
        .expect("enqueue pre-v3 data");
    tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
        .expect("enqueue pre-v3 transition");
    tx.try_enqueue_control_scoped(message(2), None, 1)
        .expect("enqueue post-transition control");

    let mut receive = Box::pin(rx.recv_batched(2, std::time::Duration::MAX));
    let first = match futures_util::poll!(receive.as_mut()) {
        std::task::Poll::Ready(Ok(Some(item))) => item,
        other => panic!("a pre-v3 front must release immediately: {other:?}"),
    };
    drop(receive);
    assert_eq!(message_id(&first), 1);
    assert_eq!(
        rx.batch_remaining, 0,
        "a pre-v3 pop must never arm a window"
    );

    let barrier = rx
        .recv_batched(2, std::time::Duration::MAX)
        .await
        .expect("queue remains healthy")
        .expect("transition barrier crosses the fence");
    assert!(
        barrier.transition_barrier,
        "expected the transition barrier row"
    );
    assert_eq!(
        rx.batch_remaining, 0,
        "crossing the fence must not arm a window"
    );
    assert_eq!(
        message_id(
            &rx.recv_batched(2, std::time::Duration::MAX)
                .await
                .expect("queue remains healthy")
                .expect("post-fence row releases immediately")
        ),
        2
    );
    drop(tx);
    assert!(rx
        .recv_batched(2, std::time::Duration::MAX)
        .await
        .expect("queue reaches clean EOF")
        .is_none());
}

/// The legacy-lane classing rule is load-bearing now that its Latest arm is
/// gone (#444): this plants a corrupt `Some(Latest)` row directly in the
/// lane behind one legitimate row and expects fail-closed behavior from
/// both consumers — the healthy row still releases, then the queue refuses
/// every further pop as a terminal accountability breach instead of
/// guessing FIFO semantics for the corrupted row.
#[tokio::test(start_paused = true)]
async fn latest_row_on_legacy_lane_fails_closed_as_accountability_breach() {
    // Each consumer seam maps the internal terminal state to the same
    // public `TryReceiveError::AccountabilityFailed`.
    #[derive(Clone, Copy)]
    enum Consumer {
        Unbatched,
        Batched,
        Coalescible,
    }
    async fn pop(
        rx: &mut OutboundReceiver,
        consumer: Consumer,
    ) -> Result<Option<QueuedOutbound>, TryReceiveError> {
        match consumer {
            Consumer::Unbatched => rx.recv().await,
            Consumer::Batched => rx.recv_batched(2, std::time::Duration::MAX).await,
            Consumer::Coalescible => rx.try_recv_coalescible(GameDataEncoding::Json),
        }
    }
    let consumers = [
        ("unbatched recv", Consumer::Unbatched),
        ("batched recv", Consumer::Batched),
        ("coalescible pop", Consumer::Coalescible),
    ];
    for (context, consumer) in consumers {
        let (tx, mut rx) = channel(4, 4);
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
            .expect("enqueue healthy pre-v3 data (forced Reliable)");
        {
            let mut state = rx.shared.state();
            let generation = state.receive_generation;
            state.legacy.push_back(QueuedOutbound {
                payload: OutboundPayload::Message(message(2)),
                delivery_class: Some(DeliveryClass::Latest),
                metadata: None,
                enqueued_at: Instant::now(),
                generation,
                transition_barrier: false,
            });
        }

        let healthy = pop(&mut rx, consumer)
            .await
            .unwrap_or_else(|error| {
                panic!("{context}: queue remains healthy before the corrupt front: {error:?}")
            })
            .unwrap_or_else(|| panic!("{context}: rows ahead of the corrupt row are unaffected"));
        assert_eq!(message_id(&healthy), 1, "{context}");

        let terminal = pop(&mut rx, consumer).await;
        assert!(
            matches!(terminal, Err(TryReceiveError::AccountabilityFailed)),
            "{context}: the corrupt Latest front must fail the queue closed: {terminal:?}"
        );
        let sticky = pop(&mut rx, consumer).await;
        assert!(
            matches!(sticky, Err(TryReceiveError::AccountabilityFailed)),
            "{context}: terminal failure must be sticky: {sticky:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn unrepresentable_batch_deadline_waits_for_last_permit() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
        .expect("enqueue final latest value");
    let permit = tx
        .try_reserve_control()
        .expect("reserve producer capability");
    drop(tx);

    let mut receive = Box::pin(rx.recv_batched(2, std::time::Duration::MAX));
    assert!(
        futures_util::poll!(receive.as_mut()).is_pending(),
        "an outstanding permit keeps coalescing open after the last sender drops"
    );
    drop(permit);
    let item = receive
        .await
        .expect("queue remains healthy")
        .expect("final permit wake drains buffered data");
    assert_eq!(message_id(&item), 1);
    assert!(rx
        .recv_batched(2, std::time::Duration::MAX)
        .await
        .expect("queue reaches EOF after final permit")
        .is_none());
}

/// A `Latest` key that is superseded faster than `batch_interval` must
/// still reach the socket. The coalesce window measures how long the KEY has
/// been pending, not how long the newest value has been: restarting it on
/// every supersede starves state sync indefinitely while still spending a
/// `DeliveryReport` frame per update.
#[tokio::test(start_paused = true)]
async fn continuously_superseded_latest_key_still_reaches_the_socket() {
    let batch_interval = std::time::Duration::from_millis(16);
    let supersede_gap = std::time::Duration::from_millis(8);
    let (tx, mut rx) = channel(8, 64);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
        .unwrap();

    let started = Instant::now();
    let mut delivered_data = Vec::new();
    for seq in 2..=20u64 {
        tokio::time::advance(supersede_gap).await;
        tx.try_enqueue_data(data(seq, DeliveryClass::Latest, Some(10), seq))
            .unwrap();
        // Drain everything releasable at this instant without advancing the
        // clock, so only the coalesce rule decides what reaches the socket.
        loop {
            let mut receive = std::pin::pin!(rx.recv_batched(10, batch_interval));
            match futures_util::poll!(receive.as_mut()) {
                std::task::Poll::Ready(Ok(Some(item))) => {
                    if item.class() == Some(DeliveryClass::Latest) {
                        delivered_data.push((message_id(&item), Instant::now()));
                    }
                }
                std::task::Poll::Ready(other) => panic!("queue ended early: {other:?}"),
                std::task::Poll::Pending => break,
            }
        }
    }

    // The key is pending for the whole run, so no value may wait longer than
    // one coalesce window past the instant its key became pending. Bounding
    // the gap BETWEEN releases (rather than counting them) states exactly
    // that: a release, the next enqueue that reopens the window, and that
    // window elapsing.
    let max_wait = batch_interval + supersede_gap;
    let mut previous = started;
    for (id, released_at) in &delivered_data {
        let waited = released_at.duration_since(previous);
        assert!(
                waited <= max_wait,
                "value {id} left the key unsent for {waited:?} (bound {max_wait:?}): {delivered_data:?}"
            );
        previous = *released_at;
    }
    assert!(
        !delivered_data.is_empty() && previous.elapsed() <= max_wait,
        "the key must still be reaching the socket when the run ends: {delivered_data:?}"
    );
    // ...and the window must still coalesce. Under the paused clock the
    // cadence is exact: a value is released one window after its key became
    // pending, and the next enqueue reopens the window, so releases are
    // `batch_interval + supersede_gap` apart. A regression that abandons
    // coalescing — releasing on every supersede, spending exactly the
    // per-update frame the window exists to avoid — exceeds this.
    let elapsed = supersede_gap.saturating_mul(19);
    let max_releases = elapsed.as_millis() / max_wait.as_millis() + 1;
    assert!(
        delivered_data.len() as u128 <= max_releases,
        "the coalesce window must still hold values back: {} releases over {elapsed:?} \
             (at most {max_releases} at one per {max_wait:?})",
        delivered_data.len()
    );
}

/// Regression: issue #198 — the outbound batch timer must never delay
/// latency-sensitive traffic. Only `Latest` waits for a fuller batch (to
/// coalesce); `Reliable` and `Volatile` are released immediately, on both
/// the pre-v3 legacy FIFO lane and the v3 data lane. Under the paused clock
/// an idle-hold shows up as elapsed virtual time; the release must be
/// instantaneous (`Duration::ZERO`).
#[tokio::test(start_paused = true)]
async fn regression_198_latency_sensitive_data_bypasses_batch_timer() {
    for v3 in [false, true] {
        for class in [DeliveryClass::Reliable, DeliveryClass::Volatile] {
            let (tx, mut rx) = channel(4, 4);
            if v3 {
                tx.set_protocol_version(3);
            }
            tx.try_enqueue_data(data(1, class, None, 1)).unwrap();

            let started = Instant::now();
            let item = rx
                .recv_batched(10, std::time::Duration::from_millis(16))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(message_id(&item), 1);
            assert_eq!(
                started.elapsed(),
                std::time::Duration::ZERO,
                "class {class:?} (v3={v3}) must not be held by the 16ms batch timer (#198)"
            );
        }
    }
}

/// Regression: issue #198 refinement — a `Reliable` release must not start a
/// batch, so a `Latest` queued behind it keeps its own coalesce wait instead
/// of riding out immediately. Proves the batch is armed only by a `Latest`
/// front.
#[tokio::test(start_paused = true)]
async fn regression_198_latest_behind_reliable_still_coalesces() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(10), 2))
        .unwrap();

    // The Reliable front is released immediately without arming a batch.
    let started = Instant::now();
    let first = rx
        .recv_batched(4, std::time::Duration::from_secs(10))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message_id(&first), 1);
    assert_eq!(
        started.elapsed(),
        std::time::Duration::ZERO,
        "Reliable must not be held by the batch timer (#198)"
    );

    // The trailing Latest now waits its coalesce window; a newer same-key
    // value supersedes it during the wait.
    let waiter = tokio::spawn(async move {
        let report = rx
            .recv_batched(4, std::time::Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();
        let successor = rx
            .recv_batched(4, std::time::Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();
        (report, successor)
    });
    tokio::task::yield_now().await;
    assert!(
        !waiter.is_finished(),
        "a Latest behind a Reliable must still wait to coalesce"
    );

    tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(10), 3))
        .unwrap();
    tokio::time::advance(std::time::Duration::from_secs(10)).await;

    let (gap, successor) = waiter.await.unwrap();
    assert_eq!(report(gap).gaps[0].from_seq, 2);
    assert_eq!(message_id(&successor), 3);
}

/// A control pop between pops of one fully-armed `Latest` acceleration
/// window must leave `batch_remaining` untouched. A four-row phase armed
/// off depth releases row-by-row with one slot per row; if an interleaved
/// control consumed a slot, the final row would miss its still-open
/// acceleration and block on the full batch interval (the re-arm below the
/// ready gate cannot rescue it until that interval expires, exposing both
/// latency and supersede-widening). Control latency is free by contract
/// (#198 class), so it must not be billed to Latest's window.
#[tokio::test(start_paused = true)]
async fn interleaved_control_pop_preserves_armed_latest_batch_budget() {
    let (tx, mut rx) = channel(8, 8);
    tx.set_protocol_version(3);
    for seq in 1..=4_u64 {
        let key = u32::try_from(seq * 10).expect("test keys fit in u32");
        tx.try_enqueue_data(data(seq, DeliveryClass::Latest, Some(key), seq))
            .unwrap();
    }

    // The first pop sees four same-generation Latest rows against
    // batch_size 4, so depth alone releases it instantly while arming a
    // four-slot window.
    let started = Instant::now();
    let first = rx
        .recv_batched(4, std::time::Duration::from_secs(10))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message_id(&first), 1);

    tx.try_enqueue_control(message(100)).unwrap();
    let second = rx
        .recv_batched(4, std::time::Duration::from_secs(10))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        message_id(&second),
        100,
        "same-generation control precedes queued data"
    );

    for expected in [2, 3, 4] {
        let item = rx
            .recv_batched(4, std::time::Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message_id(&item), expected);
    }
    assert_eq!(
        started.elapsed(),
        std::time::Duration::ZERO,
        "every drain step must resolve without re-entering a wait window"
    );
}

#[tokio::test(start_paused = true)]
async fn batching_wait_preserves_pre_v3_fifo_across_message_kinds() {
    // Pre-v3 FIFO is preserved and, per issue #198, latency-sensitive
    // Reliable data is not held by the batch timer: the data frame and the
    // trailing control frame are both delivered immediately, in order.
    let (tx, mut rx) = channel(4, 1);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    tx.try_enqueue_control(message(2)).unwrap();

    let started = Instant::now();
    let first = rx
        .recv_batched(4, std::time::Duration::from_secs(10))
        .await
        .unwrap()
        .unwrap();
    let second = rx
        .recv_batched(4, std::time::Duration::from_secs(10))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((message_id(&first), message_id(&second)), (1, 2));
    assert_eq!(
        started.elapsed(),
        std::time::Duration::ZERO,
        "Reliable data and control must not be held by the batch timer (#198)"
    );
}

#[tokio::test]
async fn latest_supersession_appends_successor_and_reports_exact_predecessor() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
        .unwrap();
    tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(20), 2))
        .unwrap();
    assert_eq!(
        tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(10), 3))
            .unwrap(),
        EnqueueOutcome {
            enqueued: true,
            losses: 1
        }
    );

    let report = report(rx.recv().await.unwrap().unwrap());
    assert_eq!(report.gaps.len(), 1);
    assert_eq!(report.gaps[0].from_seq, 1);
    assert_eq!(report.gaps[0].to_seq, 1);
    assert_eq!(report.gaps[0].reason, DeliveryGapReason::LatestSuperseded);
    assert_eq!(report.per_class.latest.superseded, 1);
    // Remove-and-append preserves global sequence order across keys.
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 3);
}

fn binary_latest(seq: u64, key: u32) -> OutboundData {
    OutboundData::new(
        Arc::new(ServerMessage::GameDataBinary {
            from_player: PlayerId::from_u128(1),
            encoding: GameDataEncoding::MessagePack,
            payload: vec![0x81, 0xa1, 0x78, 0x01].into(),
            seq: Some(seq),
            epoch: Some(1),
            class: Some(DeliveryClass::Latest),
            key: Some(key),
            sender_index: Some(0),
            codec: None,
        }),
        DataDeliveryMetadata {
            class: DeliveryClass::Latest,
            key: Some(key),
            from_player: PlayerId::from_u128(1),
            room_id: RoomId::from_u128(2),
            epoch: 1,
            seq,
        },
    )
}

/// #2049: a classified binary payload from a compact sender keeps its
/// class for a compact recipient and for a v3 JSON recipient (whose
/// fallback echoes the class). A v3 binary-map recipient in the payload's
/// format has no class field on its frame, so it gets the payload as
/// reliable: nothing is superseded and no gap is reported.
#[tokio::test]
async fn classified_binary_is_reliable_only_for_a_same_format_binary_map_recipient() {
    for (format, compact, superseded) in [
        (GameDataEncoding::MessagePack, true, true),
        (GameDataEncoding::Json, true, true),
        (GameDataEncoding::Json, false, true),
        (GameDataEncoding::MessagePack, false, false),
    ] {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.set_game_data_format(format);
        tx.set_compact_game_data(compact);
        tx.try_enqueue_data(binary_latest(1, 10)).unwrap();
        let outcome = tx.try_enqueue_data(binary_latest(2, 10)).unwrap();
        assert_eq!(
            outcome.losses,
            u64::from(superseded),
            "format={format:?} compact={compact}"
        );
        if superseded {
            let report = report(rx.recv().await.unwrap().unwrap());
            assert_eq!(report.gaps.len(), 1);
            assert_eq!(report.gaps[0].from_seq, 1);
            assert_eq!(report.gaps[0].reason, DeliveryGapReason::LatestSuperseded);
            assert_eq!(report.per_class.latest.superseded, 1);
        } else {
            for _ in 0..2 {
                let queued = rx.recv().await.unwrap().unwrap();
                assert_eq!(queued.delivery_class, Some(DeliveryClass::Reliable));
                let message = match &queued.payload {
                    OutboundPayload::Message(message) => message.as_ref(),
                    OutboundPayload::Data(delivery) => delivery.message(),
                    OutboundPayload::DeliveryReport(report) => {
                        panic!("expected data, got {report:?}")
                    }
                };
                assert!(matches!(message, ServerMessage::GameDataBinary { .. }));
            }
            let next = rx.try_recv();
            assert!(matches!(next, Err(TryReceiveError::Empty)), "no report");
        }
    }
}

/// #2049: a same-format v3 binary-map recipient reads a classified binary
/// payload as reliable. When its data lane is full, the item that comes
/// back for the retry must still pass the metadata check, so a waiting
/// sender can enqueue it once space frees instead of closing the recipient.
#[tokio::test]
async fn a_full_retry_of_a_binary_payload_read_as_reliable_keeps_valid_metadata() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.set_game_data_format(GameDataEncoding::MessagePack);
    tx.set_compact_game_data(false);
    for seq in 1..=4 {
        tx.try_enqueue_data(binary_latest(seq, 10)).unwrap();
    }
    let Err(TryEnqueueError::Full(returned, _witness)) = tx.try_enqueue_data(binary_latest(5, 10))
    else {
        panic!("expected a full data lane");
    };
    assert!(returned.metadata_matches_message());
    let queued = rx.recv().await.unwrap().unwrap();
    assert_eq!(queued.delivery_class, Some(DeliveryClass::Reliable));
    tx.try_enqueue_data(returned)
        .expect("the returned item enqueues once space frees");
}

/// The coalescing scan matches the full `(from_player, room_id, key)`
/// composition: an equal application key from a different stream owner or
/// routed through a different room is an independent value. Dropping either
/// discriminant would silently merge unrelated gameplay streams and emit a
/// causal gap for data that was never superseded.
#[tokio::test]
async fn latest_supersede_requires_matching_stream_owner_and_room() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data_for(1, DeliveryClass::Latest, Some(10), 1, 1, 1, 2))
        .unwrap();

    assert_eq!(
        tx.try_enqueue_data(data_for(2, DeliveryClass::Latest, Some(10), 1, 2, 3, 2))
            .unwrap(),
        EnqueueOutcome {
            enqueued: true,
            losses: 0
        },
        "a different player's equal key must not supersede"
    );
    assert_eq!(
        tx.try_enqueue_data(data_for(3, DeliveryClass::Latest, Some(10), 1, 3, 1, 9))
            .unwrap(),
        EnqueueOutcome {
            enqueued: true,
            losses: 0
        },
        "an equal key from another room must not supersede"
    );

    {
        let state = rx.shared.state();
        assert_eq!(state.data.len(), 3);
        assert_eq!(state.delivery_counters().latest.superseded, 0);
        drop(state);
    }
    drop(tx);
    let drained = drain_to_end(&mut rx).await;
    assert_eq!(
        drained.iter().map(message_id).collect::<Vec<_>>(),
        vec![1, 2, 3],
        "all three independent values must survive in enqueue order"
    );
    for item in &drained {
        assert!(
            !matches!(&item.payload, OutboundPayload::DeliveryReport(_)),
            "an independent stream must never produce an omission gap"
        );
    }
}

/// The coalescing scan matches the full `(from_player, room_id, key)`
/// composition: two distinct application keys of one sender in one room are
/// independent streams. Dropping the `key` discriminant would coalesce
/// unrelated state channels of the same player and emit a causal gap for
/// data that was never superseded.
#[tokio::test]
async fn latest_supersede_requires_the_matching_key_value() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    assert_eq!(
        tx.try_enqueue_data(data_for(1, DeliveryClass::Latest, Some(7), 1, 1, 1, 2))
            .unwrap(),
        EnqueueOutcome {
            enqueued: true,
            losses: 0
        },
        "the first key's arrival must enqueue without loss"
    );

    assert_eq!(
        tx.try_enqueue_data(data_for(2, DeliveryClass::Latest, Some(8), 1, 2, 1, 2))
            .unwrap(),
        EnqueueOutcome {
            enqueued: true,
            losses: 0
        },
        "a different key of the same sender must not supersede"
    );

    {
        let state = rx.shared.state();
        assert_eq!(state.data.len(), 2);
        assert_eq!(state.delivery_counters().latest.superseded, 0);
        drop(state);
    }
    drop(tx);
    let drained = drain_to_end(&mut rx).await;
    assert_eq!(
        drained.iter().map(message_id).collect::<Vec<_>>(),
        vec![1, 2],
        "both keys' newest values must survive in enqueue order"
    );
    for (item, key) in drained.iter().zip([Some(7), Some(8)]) {
        assert!(
            !matches!(&item.payload, OutboundPayload::DeliveryReport(_)),
            "independent keys must never produce an omission gap"
        );
        assert!(
            matches!(&item.payload, OutboundPayload::Message(message)
                    if matches!(message.as_ref(), ServerMessage::GameData {
                        key: carried, ..
                    } if *carried == key)),
            "each stream must keep its own key metadata"
        );
    }
}

/// After a room transition, both eviction scans see only current-generation
/// rows: a pre-transition `Latest` row can never be matched as a same-key
/// predecessor and no pre-transition `Volatile` row can be picked as an
/// eviction victim, so saturating the data lane reports `LatestDroppedFull`
/// instead of touching cross-generation rows. The dropped arrival is
/// reported causally and every retained row drains in fence order.
#[tokio::test]
async fn room_transition_shields_stale_generation_rows_from_latest_scans() {
    let (tx, mut rx) = channel(3, 4);
    tx.set_protocol_version(3);
    // A stale same-key `Latest` predecessor and a stale `Volatile` victim
    // candidate: a scan that ignores generations would touch either.
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
        .unwrap();
    tx.try_enqueue_data(data(5, DeliveryClass::Volatile, None, 1))
        .unwrap();
    tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
        .unwrap();
    // Saturate the data lane with a current-generation Reliable neighbor.
    tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
        .unwrap();
    assert_eq!(rx.shared.state().data.len(), 3);

    let outcome = tx
        .try_enqueue_data(data(3, DeliveryClass::Latest, Some(10), 3))
        .unwrap();
    assert_eq!(
        outcome,
        EnqueueOutcome {
            enqueued: false,
            losses: 1
        },
        "no current-generation same-key predecessor and no volatile \
             victim means the arrival drops full"
    );
    {
        let state = rx.shared.state();
        assert_eq!(state.data.len(), 3);
        let counters = state.delivery_counters();
        assert_eq!(counters.latest.dropped_full, 1);
        assert_eq!(counters.latest.superseded, 0);
        assert_eq!(counters.volatile.dropped, 0);
        drop(state);
    }
    assert!(!tx.is_closed());

    drop(tx);
    let drained = drain_to_end(&mut rx).await;
    assert_eq!(drained.len(), 5);
    assert_eq!(message_id(&drained[0]), 1, "the stale Latest survived");
    assert_eq!(
        message_id(&drained[1]),
        5,
        "the stale Volatile survived as a potential victim"
    );
    assert!(
        matches!(&drained[2].payload, OutboundPayload::Message(message)
                if matches!(message.as_ref(), ServerMessage::RoomLeft)),
        "the transition barrier gates current-generation delivery"
    );
    let dropped_report = report(drained[3].clone());
    assert_eq!(dropped_report.gaps.len(), 1);
    assert_eq!(dropped_report.gaps[0].from_seq, 3);
    assert_eq!(dropped_report.gaps[0].to_seq, 3);
    assert_eq!(
        dropped_report.gaps[0].reason,
        DeliveryGapReason::LatestDroppedFull
    );
    assert_eq!(dropped_report.per_class.latest.dropped_full, 1);
    assert_eq!(message_id(&drained[4]), 2, "the Reliable neighbor survived");
}

#[tokio::test]
async fn sustained_latest_overload_coalesces_reports_without_fail_close() {
    let (tx, mut rx) = channel(1, 1);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
        .unwrap();
    for seq in 2..=1_000 {
        let outcome = tx
            .try_enqueue_data(data(seq, DeliveryClass::Latest, Some(10), seq))
            .unwrap();
        assert!(outcome.enqueued);
        assert_eq!(outcome.losses, 1);
    }

    let report = report(rx.recv().await.unwrap().unwrap());
    assert_eq!(report.gaps.len(), 1);
    assert_eq!(report.gaps[0].from_seq, 1);
    assert_eq!(report.gaps[0].to_seq, 999);
    assert_eq!(report.per_class.latest.superseded, 999);
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1_000);
    assert!(!tx.is_closed());
}

#[test]
fn nonmergeable_gap_reports_are_bounded_by_control_capacity() {
    let worst_case = DeliveryGap {
        from_player: PlayerId::from_u128(u128::MAX),
        epoch: u32::MAX,
        from_seq: u64::MAX,
        to_seq: u64::MAX,
        reason: DeliveryGapReason::LatestDroppedFull,
    };
    let wire_size = serde_json::to_vec(&ServerMessage::DeliveryReport(Box::new(
        DeliveryReportPayload {
            per_class: DeliveryCountersByClass::default(),
            gaps: vec![worst_case; DELIVERY_REPORT_MAX_GAPS],
        },
    )))
    .expect("worst-case report serializes")
    .len();
    assert!(
        wire_size < 64 * 1024,
        "bounded report must fit the default WebSocket frame cap: {wire_size} bytes"
    );

    fn fill_nonmergeable_gaps(
        control_capacity: usize,
        count: usize,
    ) -> (OutboundSender, OutboundReceiver, bool) {
        let (tx, rx) = channel(1, control_capacity);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        let mut accountability_failed = false;
        for index in 0..count {
            let seq = u64::try_from(index).expect("test index fits u64") + 2;
            let (class, key) = if index.is_multiple_of(2) {
                (
                    DeliveryClass::Latest,
                    Some(u32::try_from(seq).expect("test sequence fits u32")),
                )
            } else {
                (DeliveryClass::Volatile, None)
            };
            match tx.try_enqueue_data(data(seq, class, key, seq)) {
                Ok(_) => {}
                Err(TryEnqueueError::AccountabilityUnavailable(_)) => {
                    accountability_failed = true;
                    break;
                }
                Err(other) => panic!("unexpected enqueue failure: {other:?}"),
            }
        }
        (tx, rx, accountability_failed)
    }

    let (tx, rx, failed) = fill_nonmergeable_gaps(2, DELIVERY_REPORT_MAX_GAPS + 1);
    assert!(!failed, "a second control slot should hold overflow");
    let gap_counts: Vec<_> = rx
        .shared
        .state()
        .control
        .iter()
        .map(|queued| match &queued.payload {
            OutboundPayload::DeliveryReport(report) => report.gaps.len(),
            other => panic!("expected delivery report, got {other:?}"),
        })
        .collect();
    assert_eq!(gap_counts, vec![DELIVERY_REPORT_MAX_GAPS, 1]);
    let state = rx.shared.state();
    let reports: Vec<_> = state
        .control
        .iter()
        .map(|queued| match &queued.payload {
            OutboundPayload::DeliveryReport(report) => report,
            other => panic!("expected delivery report, got {other:?}"),
        })
        .collect();
    assert_eq!(reports[0].per_class.latest.dropped_full, 128);
    assert_eq!(reports[0].per_class.volatile.dropped, 128);
    assert_eq!(reports[1].per_class.latest.dropped_full, 129);
    assert_eq!(reports[1].per_class.volatile.dropped, 128);
    drop(state);
    assert!(!tx.is_closed());

    let (tx, rx, failed) = fill_nonmergeable_gaps(1, DELIVERY_REPORT_MAX_GAPS + 1);
    assert!(failed);
    let state = rx.shared.state();
    let OutboundPayload::DeliveryReport(report) = &state.control[0].payload else {
        panic!("expected bounded delivery report")
    };
    assert_eq!(report.gaps.len(), DELIVERY_REPORT_MAX_GAPS);
    assert_eq!(state.data.len(), 1, "failed omission must not mutate data");
    drop(state);
    assert!(tx.is_closed());
}

/// A queued report popped while the writer still holds coalesced omissions
/// must not advertise an `unsupported_format` delta it carries no ranges for:
/// the writer flushes those ranges in their own frame immediately after, and
/// a counter that moved early would then be reported as lower.
#[tokio::test]
async fn a_queued_report_never_advances_the_unsupported_frontier() {
    let (tx, mut rx) = channel(1, 2);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    let active = rx.recv().await.unwrap().unwrap();
    let active_metadata = active.metadata.expect("stamped active data");

    tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
        .unwrap();
    tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(3), 3))
        .unwrap();

    assert!(
        rx.record_unsupported_format(active_metadata),
        "the first omission coalesces instead of costing its own frame"
    );

    let mut queued = report(rx.recv().await.unwrap().unwrap());
    assert_eq!(queued.per_class.latest.dropped_full, 1);
    assert_eq!(
        rx.shared.state().wire_counters(),
        DeliveryCountersByClass::default(),
        "popping a report must not advance the frontier before its write succeeds"
    );
    rx.prepare_report_for_wire(&mut queued);
    assert_eq!(
        queued.per_class.reliable.unsupported_format, 0,
        "the frontier may not advance without the ranges that explain it"
    );
    let reasons: Vec<_> = queued.gaps.iter().map(|gap| gap.reason).collect();
    assert_eq!(reasons, vec![DeliveryGapReason::LatestDroppedFull]);

    // Until that frame is confirmed written it may never reach the
    // recipient, so a report built now must not inherit its deltas: the
    // coalesced report is built on the last frame that actually landed.
    let unconfirmed = rx
        .pending_unsupported_report()
        .expect("a teardown must still be able to report the coalesced range");
    assert_eq!(
        unconfirmed.per_class.latest.dropped_full, 0,
        "an unwritten frame's deltas must not ride along on a later report"
    );
    assert_eq!(unconfirmed.per_class.reliable.unsupported_format, 1);

    rx.confirm_report_written(queued.per_class);
    let pending = rx
        .pending_unsupported_report()
        .expect("the coalesced range is still waiting for its own frame");
    assert_eq!(
        pending.per_class.latest.dropped_full, 1,
        "once that frame landed, the report builds on the counters it carried"
    );
    assert_eq!(pending.per_class.reliable.unsupported_format, 1);
    assert_eq!(pending.gaps.len(), 1);
    assert_eq!(pending.gaps[0].reason, DeliveryGapReason::UnsupportedFormat);
}

#[test]
fn report_write_guard_preserves_evidence_and_fences_retries() {
    let (tx, rx) = channel(1, 1);
    tx.set_protocol_version(3);
    assert!(rx.record_unsupported_format(unsupported_metadata(DeliveryClass::Reliable, 4, 1)));
    let evidence = rx.pending_unsupported_report().expect("pending evidence");
    rx.begin_report_write().resolve();
    assert!(
        !rx.report_write_is_ambiguous(),
        "a resolved write does not fence reports"
    );
    rx.record_abandoned_in_flight_write();
    assert!(
        !rx.report_write_is_ambiguous(),
        "cancelled game data must not suppress known pending reports"
    );
    drop(rx.begin_report_write());
    assert!(rx.report_write_is_ambiguous());
    assert!(rx.abandoned_in_flight_write());
    assert_eq!(rx.pending_unsupported_report(), Some(evidence));
    assert_eq!(
        rx.shared.state().wire_counters(),
        DeliveryCountersByClass::default()
    );
    rx.begin_report_write().resolve();
    assert!(
        rx.report_write_is_ambiguous(),
        "ambiguity is sticky for the physical connection"
    );
}

/// The ranges must survive a write that never completes: the send task's
/// close `select!` can cancel between building the report and committing it,
/// and coalescing means a lost frame would take a whole burst with it.
#[test]
fn an_uncommitted_report_leaves_every_range_pending() {
    let (tx, rx) = channel(1, 1);
    tx.set_protocol_version(3);
    for seq in 1..=3 {
        assert!(rx.record_unsupported_format(unsupported_metadata(
            DeliveryClass::Reliable,
            4,
            seq
        )));
    }

    let first = rx
        .pending_unsupported_report()
        .expect("a coalesced range is pending");
    assert_eq!(first.per_class.reliable.unsupported_format, 3);

    // Peeking is idempotent and preserves evidence. A socket-write guard
    // separately fences re-emission when the sink may retain a copy.
    let retry = rx
        .pending_unsupported_report()
        .expect("an uncommitted report stays pending");
    assert_eq!(retry, first);

    rx.commit_pending_unsupported_report(&retry);
    assert!(
        rx.pending_unsupported_report().is_none(),
        "a committed report retires its ranges"
    );
    assert_eq!(
        rx.shared
            .state()
            .wire_counters()
            .reliable
            .unsupported_format,
        3,
        "the frontier advances on commit, and only then"
    );
}

#[tokio::test]
async fn per_class_metrics_conserve_every_terminal_outcome() {
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let (tx, mut rx) = channel_with_metrics(2, 4, Arc::clone(&metrics));
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(7), 2))
        .unwrap();
    tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(7), 3))
        .unwrap();
    tx.try_enqueue_data(data(4, DeliveryClass::Volatile, None, 4))
        .unwrap();

    let _report = report(rx.recv().await.unwrap().unwrap());
    for _ in 0..2 {
        let queued = rx.recv().await.unwrap().unwrap();
        rx.record_written(queued.class().unwrap());
    }

    let by_class = metrics.delivery_metrics_by_class();
    assert_eq!(by_class.reliable.attempted, 1);
    assert_eq!(by_class.reliable.delivered, 1);
    assert_eq!(by_class.latest.attempted, 2);
    assert_eq!(by_class.latest.delivered, 1);
    assert_eq!(by_class.latest.superseded, 1);
    assert_eq!(by_class.volatile.attempted, 1);
    assert_eq!(by_class.volatile.dropped, 1);
    for counters in [by_class.reliable, by_class.latest, by_class.volatile] {
        assert_eq!(
            counters.attempted,
            counters.delivered
                + counters.superseded
                + counters.dropped_full
                + counters.dropped
                + counters.abandoned
                + counters.unsupported_format
        );
    }
}

#[tokio::test]
async fn latest_key_spans_sender_epochs_and_reports_the_replaced_epoch() {
    let (tx, mut rx) = channel(2, 2);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data_with_epoch(1, DeliveryClass::Latest, Some(10), 4, 8))
        .unwrap();
    tx.try_enqueue_data(data_with_epoch(2, DeliveryClass::Latest, Some(10), 5, 1))
        .unwrap();

    let report = report(rx.recv().await.unwrap().unwrap());
    assert_eq!(report.gaps[0].epoch, 4);
    assert_eq!(report.gaps[0].from_seq, 8);
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
}

/// Cross-epoch exact accounting: each incarnation restarts `seq` at 1, so
/// a sender's loss ranges from different epochs are numerically
/// overlapping and a merge that ignored `epoch` would swallow the newer
/// incarnation's loss record into the older epoch's range (the client
/// would never learn of the newer loss). The report must keep one
/// distinct range per epoch.
#[tokio::test]
async fn cross_epoch_gaps_of_one_sender_stay_distinct_ranges() {
    let (tx, mut rx) = channel(2, 2);
    tx.set_protocol_version(3);
    // Epoch 4: each successor supersedes its same-key predecessor.
    tx.try_enqueue_data(data_with_epoch(1, DeliveryClass::Latest, Some(10), 4, 1))
        .unwrap();
    tx.try_enqueue_data(data_with_epoch(2, DeliveryClass::Latest, Some(10), 4, 2))
        .unwrap();
    tx.try_enqueue_data(data_with_epoch(3, DeliveryClass::Latest, Some(10), 4, 3))
        .unwrap();
    // Epoch 5 incarnation of the same sender: the key spans epochs and the
    // seq stream restarts, so the ranges overlap numerically.
    tx.try_enqueue_data(data_with_epoch(4, DeliveryClass::Latest, Some(10), 5, 1))
        .unwrap();
    tx.try_enqueue_data(data_with_epoch(5, DeliveryClass::Latest, Some(10), 5, 2))
        .unwrap();

    let report = report(rx.recv().await.unwrap().unwrap());
    assert_eq!(
        report.gaps.len(),
        2,
        "one distinct range per epoch: {:?}",
        report.gaps
    );
    assert_eq!(
        (
            report.gaps[0].epoch,
            report.gaps[0].from_seq,
            report.gaps[0].to_seq
        ),
        (4, 1, 3)
    );
    assert_eq!(
        (
            report.gaps[1].epoch,
            report.gaps[1].from_seq,
            report.gaps[1].to_seq
        ),
        (5, 1, 1)
    );
    assert_eq!(report.per_class.latest.superseded, 4);
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 5);
}

#[tokio::test]
async fn queued_reports_materialize_current_counters_without_regression() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(1), 1))
        .unwrap();
    tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(1), 2))
        .unwrap();
    tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(2), 3))
        .unwrap();
    tx.try_enqueue_data(data(4, DeliveryClass::Latest, Some(2), 4))
        .unwrap();
    tx.try_enqueue_report_snapshot().unwrap();

    let mut first = report(rx.recv().await.unwrap().unwrap());
    rx.prepare_report_for_wire(&mut first);
    rx.confirm_report_written(first.per_class);
    let mut second = report(rx.recv().await.unwrap().unwrap());
    rx.prepare_report_for_wire(&mut second);
    assert_eq!(first.per_class.latest.superseded, 2);
    assert_eq!(second.per_class.latest.superseded, 2);
    assert_eq!(first.gaps.len(), 2);
    assert!(second.gaps.is_empty());
}

#[tokio::test]
async fn advisory_never_consumes_the_trailing_causal_report_slot() {
    for control_capacity in [1, 2, 3] {
        let (tx, mut rx) = channel(1, control_capacity);
        tx.set_protocol_version(3);
        assert_eq!(
            tx.try_enqueue_delivery_advisories(relay_stats()).unwrap(),
            control_capacity >= 2
        );
        if control_capacity == 3 {
            tx.try_enqueue_control(Arc::new(ServerMessage::PlayerReconnected {
                player_id: PlayerId::from_u128(1),
                epoch: Some(2),
                player: None,
                sender_index: None,
            }))
            .expect("lifecycle control fits before the trailing report");
        }

        let epoch = if control_capacity == 3 { 2 } else { 1 };
        tx.try_enqueue_data(data_with_epoch(1, DeliveryClass::Reliable, None, epoch, 1))
            .unwrap();
        let outcome = tx
            .try_enqueue_data(data_with_epoch(2, DeliveryClass::Latest, Some(7), epoch, 2))
            .expect("the future exact gap appends to the trailing snapshot");
        assert_eq!(outcome.losses, 1);
        assert!(!outcome.enqueued);
        assert!(
            !tx.is_closed(),
            "capacity={control_capacity}: an advisory must not fail accountability"
        );

        if control_capacity >= 2 {
            assert!(matches!(
                rx.recv().await.unwrap().unwrap().payload,
                OutboundPayload::Message(message)
                    if matches!(message.as_ref(), ServerMessage::RelayStats { .. })
            ));
        }
        if control_capacity == 3 {
            assert!(matches!(
                rx.recv().await.unwrap().unwrap().payload,
                OutboundPayload::Message(message)
                    if matches!(
                        message.as_ref(),
                        ServerMessage::PlayerReconnected {
                            player_id,
                            epoch: Some(2),
                            player: None,
                            ..
                        } if *player_id == PlayerId::from_u128(1)
                    )
            ));
        }
        let report = report(rx.recv().await.unwrap().unwrap());
        assert_eq!(report.gaps.len(), 1);
        assert_eq!(report.gaps[0].epoch, epoch);
        assert_eq!(report.gaps[0].from_seq, 2);
        assert_eq!(report.gaps[0].to_seq, 2);
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
    }
}

#[test]
fn repeated_advisory_ticks_reuse_one_appendable_report() {
    let cases: &[(usize, &[bool])] = &[
        (1, &[false, false, false]),
        (2, &[true, false, false]),
        (3, &[true, true, false]),
    ];

    for &(control_capacity, expected_stats) in cases {
        let (tx, rx) = channel(1, control_capacity);
        tx.set_protocol_version(3);
        for (tick, &expected) in expected_stats.iter().enumerate() {
            if tick == 1 {
                tx.record_abandoned(DeliveryClass::Latest, 3);
            }
            assert_eq!(
                tx.try_enqueue_delivery_advisories(relay_stats())
                    .expect("an appendable tail remains usable when the lane is full"),
                expected,
                "control_capacity={control_capacity}, tick={tick}"
            );
        }

        let state = rx.shared.state();
        assert_eq!(state.control.len(), control_capacity);
        assert_eq!(
            state
                .control
                .iter()
                .filter(|queued| matches!(&queued.payload, OutboundPayload::Message(_)))
                .count(),
            control_capacity - 1
        );
        let reports: Vec<_> = state
            .control
            .iter()
            .filter_map(|queued| match &queued.payload {
                OutboundPayload::DeliveryReport(report) => Some((queued.generation, report)),
                OutboundPayload::Message(_) | OutboundPayload::Data(_) => None,
            })
            .collect();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].0, state.enqueue_generation);
        assert!(reports[0].1.gaps.is_empty());
        assert_eq!(reports[0].1.per_class.latest.abandoned, 3);
    }
}

#[test]
fn full_advisory_report_rolls_over_only_when_capacity_exists() {
    let full_gaps: Vec<_> = (0..DELIVERY_REPORT_MAX_GAPS)
        .map(|index| DeliveryGap {
            from_player: PlayerId::from_u128(1),
            epoch: 1,
            from_seq: (index as u64) * 2 + 1,
            to_seq: (index as u64) * 2 + 1,
            reason: DeliveryGapReason::VolatileDropped,
        })
        .collect();

    for (control_capacity, expected_stats, expected_reports) in
        [(1, None, 1), (2, Some(false), 2), (3, Some(true), 2)]
    {
        let (tx, rx) = channel(1, control_capacity);
        tx.set_protocol_version(3);
        enqueue_delivery_report(&mut rx.shared.state(), full_gaps.clone());

        let result = tx.try_enqueue_delivery_advisories(relay_stats());
        match expected_stats {
            Some(expected) => assert_eq!(result.unwrap(), expected),
            None => assert!(matches!(result, Err(TryEnqueueError::Full(_, _)))),
        }

        let state = rx.shared.state();
        assert_eq!(state.control.len(), control_capacity);
        let report_lengths: Vec<_> = state
            .control
            .iter()
            .filter_map(|queued| match &queued.payload {
                OutboundPayload::DeliveryReport(report) => Some(report.gaps.len()),
                OutboundPayload::Message(_) | OutboundPayload::Data(_) => None,
            })
            .collect();
        assert_eq!(report_lengths.len(), expected_reports);
        assert_eq!(report_lengths[0], DELIVERY_REPORT_MAX_GAPS);
        if expected_reports == 2 {
            assert_eq!(report_lengths[1], 0);
        }
    }
}

#[test]
fn advisory_preserves_reservations_and_prior_generation_reports() {
    let (tx, rx) = channel(1, 2);
    tx.set_protocol_version(3);
    let permit = tx.try_reserve_control().unwrap();
    assert!(!tx.try_enqueue_delivery_advisories(relay_stats()).unwrap());
    assert!(!tx.try_enqueue_delivery_advisories(relay_stats()).unwrap());
    permit.send_control(message(9)).unwrap();

    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(7), 2))
        .expect("the reserved control and reused report leave exact gap capacity");
    let state = rx.shared.state();
    assert_eq!(state.reserved_control, 0);
    assert_eq!(state.permit_count, 0);
    assert_eq!(state.control.len(), 2);
    let OutboundPayload::DeliveryReport(report) = &state.control.back().unwrap().payload else {
        panic!("expected trailing report")
    };
    assert_eq!(report.gaps.len(), 1);
    drop(state);

    let full_gaps = vec![
        DeliveryGap {
            from_player: PlayerId::from_u128(1),
            epoch: 1,
            from_seq: 1,
            to_seq: 1,
            reason: DeliveryGapReason::VolatileDropped,
        };
        DELIVERY_REPORT_MAX_GAPS
    ];
    let (tx, rx) = channel(1, 2);
    tx.set_protocol_version(3);
    enqueue_delivery_report(&mut rx.shared.state(), full_gaps);
    let _permit = tx.try_reserve_control().unwrap();
    assert!(matches!(
        tx.try_enqueue_delivery_advisories(relay_stats()),
        Err(TryEnqueueError::Full(_, _))
    ));
    assert_eq!(rx.shared.state().control.len(), 1);

    for (control_capacity, expected_stats) in [(2, None), (3, Some(false)), (4, Some(true))] {
        let (tx, rx) = channel(1, control_capacity);
        tx.set_protocol_version(3);
        tx.try_enqueue_report_snapshot().unwrap();
        tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .unwrap();
        let result = tx.try_enqueue_delivery_advisories(relay_stats());
        match expected_stats {
            Some(expected) => assert_eq!(result.unwrap(), expected),
            None => assert!(matches!(result, Err(TryEnqueueError::Full(_, _)))),
        }

        let state = rx.shared.state();
        let report_generations: Vec<_> = state
            .control
            .iter()
            .filter_map(|queued| {
                matches!(&queued.payload, OutboundPayload::DeliveryReport(_))
                    .then_some(queued.generation)
            })
            .collect();
        let expected_generations = if expected_stats.is_some() {
            vec![0, 1]
        } else {
            vec![0]
        };
        assert_eq!(report_generations, expected_generations);
        assert_eq!(state.barriers.len(), 1);
    }
}

#[tokio::test]
async fn full_latest_evicts_oldest_volatile_before_dropping_arrival() {
    let (tx, mut rx) = channel(2, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    tx.try_enqueue_data(data(2, DeliveryClass::Volatile, None, 2))
        .unwrap();
    let outcome = tx
        .try_enqueue_data(data(3, DeliveryClass::Latest, Some(8), 3))
        .unwrap();
    assert_eq!(outcome.losses, 1);
    assert!(outcome.enqueued);
    let first_report = report(rx.recv().await.unwrap().unwrap());
    assert_eq!(first_report.gaps[0].from_seq, 2);
    assert_eq!(
        first_report.gaps[0].reason,
        DeliveryGapReason::VolatileDropped
    );
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 3);

    let (tx, mut rx) = channel(1, 2);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    let outcome = tx
        .try_enqueue_data(data(2, DeliveryClass::Latest, Some(8), 2))
        .unwrap();
    assert_eq!(
        outcome,
        EnqueueOutcome {
            enqueued: false,
            losses: 1
        }
    );
    let second_report = report(rx.recv().await.unwrap().unwrap());
    assert_eq!(second_report.gaps[0].from_seq, 2);
    assert_eq!(
        second_report.gaps[0].reason,
        DeliveryGapReason::LatestDroppedFull
    );
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
}

#[tokio::test]
async fn volatile_replaces_oldest_volatile_but_never_reliable() {
    let (tx, mut rx) = channel(3, 4);
    tx.set_protocol_version(3);
    for item in [
        data(1, DeliveryClass::Reliable, None, 1),
        data(2, DeliveryClass::Volatile, None, 2),
        data(3, DeliveryClass::Volatile, None, 3),
    ] {
        tx.try_enqueue_data(item).unwrap();
    }
    tx.try_enqueue_data(data(4, DeliveryClass::Volatile, None, 4))
        .unwrap();
    let report = report(rx.recv().await.unwrap().unwrap());
    assert_eq!(report.gaps[0].from_seq, 2);
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 3);
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 4);
}

#[tokio::test]
async fn legacy_prefix_stays_ahead_of_post_negotiation_control() {
    let (tx, mut rx) = channel(2, 2);
    tx.try_enqueue_control(message(1)).unwrap();
    tx.set_protocol_version(3);
    tx.try_enqueue_control(message(2)).unwrap();
    assert!(rx.try_recv_control().unwrap().is_none());
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
    assert_eq!(message_id(&rx.try_recv_control().unwrap().unwrap()), 2);
}

#[test]
fn class_counts_ignore_control_and_treat_pre_v3_lossy_as_reliable() {
    let (tx, rx) = channel(2, 1);
    tx.try_enqueue_control(message(1)).unwrap();
    tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(3), 1))
        .unwrap();
    assert_eq!(
        rx.count_by_class(),
        [
            (DeliveryClass::Reliable, 1),
            (DeliveryClass::Latest, 0),
            (DeliveryClass::Volatile, 0),
        ]
    );
}

#[test]
fn queue_rejects_control_data_and_mismatched_delivery_metadata() {
    let (tx, rx) = channel(2, 2);
    tx.set_protocol_version(3);
    let game_data = data(1, DeliveryClass::Reliable, None, 1);
    assert!(matches!(
        tx.try_enqueue_control(Arc::new(game_data.delivery.message().clone())),
        Err(TryEnqueueError::InvalidMetadata(_))
    ));
    let permit = tx.try_reserve_control().unwrap();
    assert!(permit
        .send_control(Arc::new(game_data.delivery.message().clone()))
        .is_err());
    {
        let state = rx.shared.state();
        assert_eq!(state.reserved_control, 0);
        assert_eq!(state.permit_count, 0);
    }
    tx.try_enqueue_control(message(8))
        .expect("invalid permit payload must release its reserved slot");

    let stamped_without_metadata =
        OutboundData::reliable_unstamped(Arc::new(game_data.delivery.message().clone()));
    assert!(matches!(
        tx.try_enqueue_data(stamped_without_metadata),
        Err(TryEnqueueError::InvalidMetadata(_))
    ));

    let mut mismatched = game_data;
    mismatched.metadata.as_mut().unwrap().seq = 9;
    assert!(matches!(
        tx.try_enqueue_data(mismatched),
        Err(TryEnqueueError::InvalidMetadata(_))
    ));
}

#[tokio::test]
async fn lossy_change_fails_closed_when_report_lane_is_full() {
    let (tx, mut rx) = channel(1, 1);
    tx.set_protocol_version(3);
    tx.try_enqueue_control(message(9)).unwrap();
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(1), 1))
        .unwrap();
    assert!(matches!(
        tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(1), 2)),
        Err(TryEnqueueError::AccountabilityUnavailable(_))
    ));
    assert!(tx.is_closed());
    assert!(matches!(
        tx.try_enqueue_control(message(10)),
        Err(TryEnqueueError::Closed(_))
    ));
    assert!(matches!(
        tx.try_reserve_control(),
        Err(ReserveError::Closed)
    ));
    let receive_error = rx
        .try_recv()
        .expect_err("accountability failure is terminal");
    assert_eq!(receive_error, TryReceiveError::AccountabilityFailed);
    assert_eq!(
        rx.try_recv_control().unwrap_err(),
        TryReceiveError::AccountabilityFailed
    );
    assert_eq!(
        rx.recv().await.unwrap_err(),
        TryReceiveError::AccountabilityFailed
    );
}

#[tokio::test]
async fn permit_drop_releases_capacity_and_last_sender_closes_receiver() {
    let (tx, mut rx) = channel(1, 1);
    tx.set_protocol_version(3);
    let permit = tx.try_reserve_control().unwrap();
    assert!(matches!(
        tx.try_enqueue_control(message(1)),
        Err(TryEnqueueError::Full(_, _))
    ));
    drop(permit);
    {
        let state = rx.shared.state();
        assert_eq!(state.reserved_control, 0);
        assert_eq!(state.permit_count, 0);
    }
    tx.try_enqueue_control(message(2)).unwrap();
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
    drop(tx);
    assert!(rx.recv().await.unwrap().is_none());
}

#[tokio::test]
async fn permit_keeps_receiver_open_after_last_sender_and_can_commit() {
    let (tx, mut rx) = channel(1, 1);
    tx.set_protocol_version(3);
    let permit = tx.try_reserve_control().unwrap();
    drop(tx);
    let receive_error = rx
        .try_recv()
        .expect_err("reserved capacity keeps the queue empty");
    assert_eq!(receive_error, TryReceiveError::Empty);
    permit.send_control(message(4)).unwrap();
    {
        let state = rx.shared.state();
        assert_eq!(state.reserved_control, 0);
        assert_eq!(state.permit_count, 0);
    }
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 4);
    assert!(rx.recv().await.unwrap().is_none());
}

#[tokio::test]
async fn last_permit_drop_wakes_receiver_after_last_sender() {
    let (tx, mut rx) = channel(1, 1);
    tx.set_protocol_version(3);
    let permit = tx.try_reserve_control().unwrap();
    drop(tx);

    let waiter = rx.recv();
    tokio::pin!(waiter);
    assert!(
        futures_util::poll!(waiter.as_mut()).is_pending(),
        "the reserved permit must keep an empty receiver live"
    );

    drop(permit);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("permit Drop must wake the already-waiting receiver")
            .expect("queue state remains valid")
            .is_none(),
        "dropping the final producer capability must wake terminal EOF"
    );
}

#[tokio::test]
async fn last_permit_commit_wakes_receiver_after_last_sender() {
    let (tx, mut rx) = channel(1, 1);
    tx.set_protocol_version(3);
    let permit = tx.try_reserve_control().unwrap();
    drop(tx);

    let waiter = rx.recv();
    tokio::pin!(waiter);
    assert!(
        futures_util::poll!(waiter.as_mut()).is_pending(),
        "the reserved permit must keep an empty receiver live"
    );

    permit.send_control(message(6)).unwrap();
    assert_eq!(
        message_id(
            &tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .expect("permit commit must wake the already-waiting receiver")
                .expect("queue state remains valid")
                .expect("the committed control must be delivered")
        ),
        6
    );
}

#[tokio::test]
async fn two_permits_conserve_counts_across_mixed_drop_and_commit() {
    let (tx, mut rx) = channel(1, 2);
    tx.set_protocol_version(3);
    let dropped = tx.try_reserve_control().unwrap();
    let committed = tx.try_reserve_control().unwrap();
    {
        let state = rx.shared.state();
        assert_eq!(state.reserved_control, 2);
        assert_eq!(state.permit_count, 2);
    }
    drop(tx);
    drop(dropped);
    {
        let state = rx.shared.state();
        assert_eq!(state.reserved_control, 1);
        assert_eq!(state.permit_count, 1);
        assert!(state.producers_open());
    }

    let delivered = {
        let waiter = rx.recv();
        tokio::pin!(waiter);
        assert!(futures_util::poll!(waiter.as_mut()).is_pending());
        committed.send_control(message(9)).unwrap();
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("the surviving permit commit must wake the receiver")
            .expect("queue state remains valid")
            .expect("the committed control must be delivered")
    };
    assert_eq!(message_id(&delivered), 9);
    {
        let state = rx.shared.state();
        assert_eq!(state.reserved_control, 0);
        assert_eq!(state.permit_count, 0);
        assert!(!state.producers_open());
    }
    assert!(rx.recv().await.unwrap().is_none());
}

#[tokio::test]
async fn stale_final_permit_wakes_receiver_to_eof_after_transition_drains() {
    let (tx, mut rx) = channel(1, 2);
    tx.set_protocol_version(3);
    let transition_sender = tx.clone();
    let permit = tx
        .try_reserve_control_scoped(0, None)
        .expect("reserve generation-zero control capacity");
    transition_sender
        .try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
        .expect("the second producer advances the generation");
    drop(tx);
    drop(transition_sender);

    assert!(matches!(
        rx.recv().await.unwrap().unwrap().payload,
        OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::RoomLeft)
    ));
    let waiter = rx.recv();
    tokio::pin!(waiter);
    assert!(
        futures_util::poll!(waiter.as_mut()).is_pending(),
        "the stale permit remains the final producer capability"
    );

    assert_eq!(
        permit
            .send_control_scoped(message(7), 0, None)
            .expect("stale scoped send resolves as cancellation"),
        EnqueueOutcome::CANCELED
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("stale cancellation must wake the already-waiting receiver")
            .expect("queue state remains valid")
            .is_none(),
        "the receiver must observe EOF after its last stale permit resolves"
    );
}

#[tokio::test]
async fn stale_final_permit_wakes_batched_receiver_to_eof_after_transition_drains() {
    let (tx, mut rx) = channel(1, 2);
    tx.set_protocol_version(3);
    let transition_sender = tx.clone();
    let permit = tx
        .try_reserve_control_scoped(0, None)
        .expect("reserve generation-zero control capacity");
    transition_sender
        .try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
        .expect("the second producer advances the generation");
    drop(tx);
    drop(transition_sender);

    assert!(matches!(
        rx.recv_batched(16, Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap()
            .payload,
        OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::RoomLeft)
    ));
    let waiter = rx.recv_batched(16, Duration::from_secs(10));
    tokio::pin!(waiter);
    assert!(
        futures_util::poll!(waiter.as_mut()).is_pending(),
        "the stale permit remains the final producer capability"
    );

    assert_eq!(
        permit
            .send_control_scoped(message(7), 0, None)
            .expect("stale scoped send resolves as cancellation"),
        EnqueueOutcome::CANCELED
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("stale cancellation must wake the batched production receiver")
            .expect("queue state remains valid")
            .is_none(),
        "the batched receiver must observe EOF after its last stale permit resolves"
    );
}

#[tokio::test]
async fn stale_transition_permit_wakes_receiver_to_eof_after_peer_transition() {
    let (tx, mut rx) = channel(1, 2);
    tx.set_protocol_version(3);
    let committed = tx
        .try_reserve_control_scoped(1, None)
        .expect("reserve the first next-generation transition permit");
    let stale = tx
        .try_reserve_control_scoped(1, None)
        .expect("reserve the second next-generation transition permit");
    committed
        .send_control_scoped(Arc::new(ServerMessage::RoomLeft), 1, None)
        .expect("the first permit commits generation one");
    drop(tx);

    assert!(matches!(
        rx.recv().await.unwrap().unwrap().payload,
        OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::RoomLeft)
    ));
    let waiter = rx.recv();
    tokio::pin!(waiter);
    assert!(
        futures_util::poll!(waiter.as_mut()).is_pending(),
        "the second transition permit remains the final producer"
    );

    assert_eq!(
        stale
            .send_control_scoped(Arc::new(ServerMessage::RoomLeft), 1, None)
            .expect("the duplicate transition resolves as stale"),
        EnqueueOutcome::CANCELED
    );
    assert!(tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("stale transition cancellation must wake the receiver")
        .expect("queue state remains valid")
        .is_none());
}

#[tokio::test]
async fn unscoped_transition_permit_error_wakes_final_receiver() {
    let (tx, mut rx) = channel(1, 1);
    tx.set_protocol_version(3);
    let permit = tx
        .try_reserve_control()
        .expect("reserve through the raw unscoped test seam");
    drop(tx);

    let waiter = rx.recv();
    tokio::pin!(waiter);
    assert!(futures_util::poll!(waiter.as_mut()).is_pending());
    assert!(
        permit
            .send_control(Arc::new(ServerMessage::RoomLeft))
            .is_err(),
        "a transition requires the DeliveryPermit scope wrapper"
    );
    assert!(tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("unscoped transition rejection must wake the receiver")
        .expect("queue state remains valid")
        .is_none());
}

#[tokio::test]
async fn closed_receiver_rejects_held_permit_and_releases_last_producer() {
    let (tx, mut rx) = channel(1, 1);
    tx.set_protocol_version(3);
    let permit = tx.try_reserve_control().unwrap();
    drop(tx);
    rx.close();

    assert!(
        permit.send_control(message(4)).is_err(),
        "a closed receiver must reject an already-reserved control"
    );
    {
        let state = rx.shared.state();
        assert_eq!(state.reserved_control, 0);
        assert_eq!(state.permit_count, 0);
        assert_eq!(state.control.len(), 0);
        assert!(!state.producers_open());
    }
    assert!(rx.recv().await.unwrap().is_none());
}

#[tokio::test]
async fn accountability_failure_rejects_held_permit_and_releases_capacity() {
    let (tx, mut rx) = channel(1, 1);
    tx.set_protocol_version(3);
    let permit = tx.try_reserve_control().unwrap();
    tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(7), 1))
        .expect("fill the data lane while control capacity is reserved");
    assert!(matches!(
        tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(7), 2)),
        Err(TryEnqueueError::AccountabilityUnavailable(_))
    ));

    assert!(
        permit.send_control(message(4)).is_err(),
        "an accountability-terminal queue must reject a held control permit"
    );
    {
        let state = rx.shared.state();
        assert_eq!(state.reserved_control, 0);
        assert_eq!(state.permit_count, 0);
        assert_eq!(state.control.len(), 0);
        assert!(!state.accepting());
    }
    assert_eq!(
        rx.recv().await.unwrap_err(),
        TryReceiveError::AccountabilityFailed
    );
}

#[tokio::test]
async fn scoped_permit_revalidates_generation_at_commit_and_releases_capacity() {
    let (tx, mut rx) = channel(1, 2);
    tx.set_protocol_version(3);
    let permit = tx
        .try_reserve_control_scoped(0, None)
        .expect("reserve generation-zero control capacity");
    tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
        .expect("the second slot admits a competing generation transition");

    assert_eq!(
        permit
            .send_control_scoped(message(4), 0, None)
            .expect("stale scoped send resolves as cancellation"),
        EnqueueOutcome::CANCELED
    );
    {
        let state = rx.shared.state();
        assert_eq!(state.reserved_control, 0);
        assert_eq!(state.permit_count, 0);
        assert_eq!(state.enqueue_generation, 1);
        assert_eq!(state.barriers.len(), 1);
        assert_eq!(state.control.len(), 0);
    }

    tx.try_enqueue_control_scoped(message(5), None, 1)
        .expect("canceled permit must return its slot to the new generation");
    assert!(matches!(
        rx.recv().await.unwrap().unwrap().payload,
        OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::RoomLeft)
    ));
    assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 5);
}

#[tokio::test]
async fn cloned_sender_keeps_receiver_open_until_last_sender_drops() {
    let (tx, mut rx) = channel(1, 1);
    let clone = tx.clone();
    drop(tx);
    let result = rx.try_recv();
    assert_eq!(result.unwrap_err(), TryReceiveError::Empty);

    drop(clone);
    assert!(rx.recv().await.unwrap().is_none());
}

#[tokio::test]
async fn waiting_receiver_observes_final_producer_enqueue_before_disconnect() {
    let (tx, mut rx) = channel(1, 1);
    let waiter = tokio::spawn(async move {
        let item = rx.recv().await;
        let closed = rx.recv().await;
        (item, closed)
    });
    tokio::task::yield_now().await;
    tx.try_enqueue_control(message(5)).unwrap();
    drop(tx);
    let (item, closed) = waiter.await.unwrap();
    assert_eq!(message_id(&item.unwrap().unwrap()), 5);
    assert!(closed.unwrap().is_none());
}

fn unsupported_metadata(class: DeliveryClass, from_player: u128, seq: u64) -> DataDeliveryMetadata {
    DataDeliveryMetadata {
        class,
        key: None,
        from_player: PlayerId::from_u128(from_player),
        room_id: RoomId::from_u128(5),
        epoch: 6,
        seq,
    }
}

/// One frame per omitted message made accountability cost the weakest
/// recipient several times the payload it replaced (issue #212). Contiguous
/// omissions must collapse into one range while the counters stay exact.
#[test]
fn unsupported_format_reports_coalesce_and_stay_exact_per_class() {
    let (tx, rx) = channel(1, 1);
    tx.set_protocol_version(3);
    for seq in 7..=9 {
        assert!(
            rx.record_unsupported_format(unsupported_metadata(DeliveryClass::Volatile, 4, seq)),
            "contiguous omissions from one sender must coalesce"
        );
    }
    // A different class cannot share a range: `UnsupportedFormat` is the one
    // gap reason every class uses, so merging across classes would lose the
    // attribution the per-class counters need.
    assert!(rx.record_unsupported_format(unsupported_metadata(DeliveryClass::Reliable, 4, 10)));
    // A different sender starts its own range.
    assert!(rx.record_unsupported_format(unsupported_metadata(DeliveryClass::Volatile, 11, 1)));

    let report = rx
        .pending_unsupported_report()
        .expect("pending accountability must be reportable");
    assert_eq!(report.per_class.volatile.unsupported_format, 4);
    assert_eq!(report.per_class.reliable.unsupported_format, 1);
    let ranges: Vec<_> = report
        .gaps
        .iter()
        .map(|gap| (gap.from_player, gap.from_seq, gap.to_seq, gap.reason))
        .collect();
    assert_eq!(
        ranges,
        vec![
            (
                PlayerId::from_u128(4),
                10,
                10,
                DeliveryGapReason::UnsupportedFormat
            ),
            (
                PlayerId::from_u128(4),
                7,
                9,
                DeliveryGapReason::UnsupportedFormat
            ),
            (
                PlayerId::from_u128(11),
                1,
                1,
                DeliveryGapReason::UnsupportedFormat
            ),
        ],
        "five omissions must be reported as three exact ranges"
    );
    rx.commit_pending_unsupported_report(&report);
    assert!(
        rx.pending_unsupported_report().is_none(),
        "a committed report leaves nothing pending"
    );
}

/// The connection's teardown flushes whatever is still coalesced, so closing
/// the queue must not strand it: `finalize_closed_connection` reports the
/// pending ranges *after* `rx.close()`, and a cleared or refused buffer there
/// would silently drop the last omissions instead of reporting them.
#[test]
fn closing_the_queue_preserves_pending_unsupported_accountability() {
    let (tx, mut rx) = channel(1, 1);
    tx.set_protocol_version(3);
    assert!(rx.record_unsupported_format(unsupported_metadata(DeliveryClass::Reliable, 4, 1)));
    rx.close();
    let report = rx
        .pending_unsupported_report()
        .expect("a closing connection must still be able to report its last omissions");
    assert_eq!(report.per_class.reliable.unsupported_format, 1);
    assert_eq!(report.gaps.len(), 1);
}

/// The pending report is bounded by the canonical per-report gap maximum.
/// Hitting the bound asks the writer to flush rather than dropping
/// accountability, and the displaced omission is held once that write lands.
#[test]
fn pending_unsupported_report_is_bounded_and_asks_for_a_flush_when_full() {
    let (tx, rx) = channel(1, 1);
    tx.set_protocol_version(3);
    // Every second sequence is a hole, so no two omissions can merge.
    let mut needed_flush = 0usize;
    let mut displaced = None;
    for index in 0..=DELIVERY_REPORT_MAX_GAPS {
        let metadata = unsupported_metadata(DeliveryClass::Reliable, 4, (index as u64) * 2);
        if !rx.record_unsupported_format(metadata) {
            needed_flush += 1;
            displaced = Some(metadata);
        }
    }
    assert_eq!(
        needed_flush, 1,
        "only the omission past the bound needs its own frame"
    );

    let full = rx
        .pending_unsupported_report()
        .expect("the bounded report is ready to write");
    assert_eq!(full.gaps.len(), DELIVERY_REPORT_MAX_GAPS);
    assert_eq!(
        full.per_class.reliable.unsupported_format,
        DELIVERY_REPORT_MAX_GAPS as u64
    );
    rx.commit_pending_unsupported_report(&full);

    // The writer holds the displaced omission only after that write landed.
    assert!(
        rx.hold_unsupported_format(displaced.expect("an omission was displaced")),
        "the emptied report has room for the displaced range"
    );
    let remainder = rx
        .pending_unsupported_report()
        .expect("the displaced omission is still accounted for");
    assert_eq!(remainder.gaps.len(), 1);
    assert_eq!(
        remainder.per_class.reliable.unsupported_format,
        DELIVERY_REPORT_MAX_GAPS as u64 + 1,
        "counters advance monotonically with the ranges that explain them"
    );
}

/// A recipient that never negotiated v3 receives no `DeliveryReport` at all,
/// so nothing may accumulate for it — a later flush would put a v3-only
/// frame on a frozen v2 wire.
#[test]
fn pre_v3_recipients_accumulate_no_delivery_report() {
    let (_tx, rx) = channel(1, 1);
    assert!(rx.record_unsupported_format(unsupported_metadata(DeliveryClass::Reliable, 4, 1)));
    assert!(rx.pending_unsupported_report().is_none());
    assert_eq!(
        rx.shared
            .state()
            .delivery_counters()
            .reliable
            .unsupported_format,
        1,
        "the omission is still counted internally"
    );
}

#[tokio::test(start_paused = true)]
async fn unsupported_notice_limiter_is_per_sender_and_reports_suppression() {
    let (_tx, rx) = channel(1, 1);
    let first = PlayerId::from_u128(1);
    let second = PlayerId::from_u128(2);

    assert_eq!(rx.unsupported_notice(first), Some(0));
    assert_eq!(rx.unsupported_notice(first), None);
    assert_eq!(rx.unsupported_notice(second), Some(0));
    tokio::time::advance(UNSUPPORTED_NOTICE_INTERVAL - Duration::from_millis(1)).await;
    assert_eq!(rx.unsupported_notice(first), None);
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(rx.unsupported_notice(first), Some(2));
    assert_eq!(rx.unsupported_notice(first), None);
}

#[tokio::test(start_paused = true)]
async fn unsupported_notice_limiter_bounds_sender_state() {
    let (_tx, rx) = channel(1, 1);
    for ordinal in 0..=MAX_UNSUPPORTED_NOTICE_SENDERS {
        assert_eq!(
            rx.unsupported_notice(PlayerId::from_u128(ordinal as u128 + 1)),
            Some(0)
        );
    }
    assert_eq!(
        rx.shared
            .unsupported_notices
            .lock()
            .expect("notice limiter poisoned")
            .as_ref()
            .expect("notice limiter initialized")
            .senders
            .len(),
        MAX_UNSUPPORTED_NOTICE_SENDERS
    );
}

#[tokio::test(start_paused = true)]
async fn reliable_sojourn_watcher_observes_enqueue_after_startup_in_both_lanes() {
    for protocol_version in [2, 3] {
        let (tx, rx) = channel(4, 4);
        tx.set_protocol_version(protocol_version);
        let mut expiry = Box::pin(rx.reliable_sojourn_expired(Duration::from_millis(100)));
        assert!(futures_util::poll!(expiry.as_mut()).is_pending());

        // Pre-v3 must watch the effective reliable class, even when the
        // producer requested a lossy class.
        let class = if protocol_version == 2 {
            DeliveryClass::Volatile
        } else {
            DeliveryClass::Reliable
        };
        tx.try_enqueue_data(data(1, class, None, 1)).unwrap();
        assert!(futures_util::poll!(expiry.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(99)).await;
        tokio::task::yield_now().await;
        assert!(
            futures_util::poll!(expiry.as_mut()).is_pending(),
            "protocol {protocol_version} must retain the full reliable budget"
        );
        tokio::time::timeout(Duration::from_millis(2), expiry)
            .await
            .unwrap_or_else(|_| panic!("protocol {protocol_version} missed reliable expiry"));
    }
}

#[tokio::test(start_paused = true)]
async fn reliable_deadline_lookup_stops_at_each_lanes_first_reliable_row() {
    // The visit count is exact at each depth, so Miri uses a shallow queue.
    const DEPTH: usize = if cfg!(miri) { 128 } else { 1_024 };
    for version in [2, 3] {
        let (tx, mut rx) = channel(DEPTH, 4);
        tx.set_protocol_version(version);
        for seq in 1..=u64::try_from(DEPTH).unwrap() {
            tx.try_enqueue_data(data(seq, DeliveryClass::Reliable, None, seq))
                .unwrap();
            tokio::time::advance(Duration::from_micros(1)).await;
        }
        let mut visits = 0;
        for seq in 1..=u64::try_from(DEPTH).unwrap() {
            {
                let state = rx.shared.state();
                let lane = if version == 2 {
                    &state.legacy
                } else {
                    &state.data
                };
                let expected = lane
                    .iter()
                    .filter(|row| row.class() == Some(DeliveryClass::Reliable))
                    .map(|row| row.enqueued_at)
                    .min();
                let actual = oldest_reliable_in_lane(&state, lane.iter().inspect(|_| visits += 1));
                assert_eq!(actual, expected);
                assert_eq!(oldest_reliable_enqueued_at(&state), expected);
            }
            let item = rx.try_recv().unwrap();
            assert_eq!(message_id(&item), seq);
        }
        assert_eq!(
            visits, DEPTH,
            "v{version}: reliable drain must use linear lookup work"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn reliable_deadlines_match_full_scan_across_lossy_rows_and_generations() {
    let (tx, mut rx) = channel(16, 16);
    tx.try_enqueue_control(message(100)).unwrap();
    tx.try_enqueue_data(data(1, DeliveryClass::Volatile, None, 1))
        .unwrap();
    tx.set_protocol_version(3);
    for (seq, class, key) in [
        (2, DeliveryClass::Latest, Some(10)),
        (3, DeliveryClass::Volatile, None),
        (4, DeliveryClass::Reliable, None),
        (5, DeliveryClass::Latest, Some(10)),
        (6, DeliveryClass::Reliable, None),
    ] {
        tokio::time::advance(Duration::from_micros(1)).await;
        tx.try_enqueue_data(data(seq, class, key, seq)).unwrap();
    }
    tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
        .unwrap();
    tokio::time::advance(Duration::from_micros(1)).await;
    tx.try_enqueue_data(data(7, DeliveryClass::Reliable, None, 7))
        .unwrap();
    for (kind, id) in [
        ("message", 100),
        ("message", 1),
        ("report", 2),
        ("message", 3),
        ("message", 4),
        ("message", 5),
        ("message", 6),
        ("barrier", 0),
        ("message", 7),
    ] {
        {
            let state = rx.shared.state();
            let expected = [&state.legacy, &state.control, &state.data, &state.barriers]
                .into_iter()
                .flatten()
                .filter(|row| row.class() == Some(DeliveryClass::Reliable))
                .map(|row| row.enqueued_at)
                .min();
            assert_eq!(oldest_reliable_enqueued_at(&state), expected);
        }
        let item = rx.try_recv().unwrap();
        match kind {
            "report" => assert_eq!(report(item).gaps[0].from_seq, id),
            "barrier" => assert!(matches!(
                item.payload,
                OutboundPayload::Message(message) if matches!(*message, ServerMessage::RoomLeft)
            )),
            _ => assert_eq!(message_id(&item), id),
        }
    }
    let empty = rx.try_recv();
    assert_eq!(empty.unwrap_err(), TryReceiveError::Empty);
    assert_eq!(rx.len(), 0);
}

#[tokio::test(start_paused = true)]
async fn reliable_sojourn_watcher_rechecks_removed_rows_and_fresh_successors() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    let mut expiry = Box::pin(rx.reliable_sojourn_expired(Duration::from_millis(100)));
    assert!(futures_util::poll!(expiry.as_mut()).is_pending());
    tokio::time::advance(Duration::from_millis(50)).await;
    assert_eq!(message_id(&rx.try_recv().unwrap()), 1);

    // Settle the obsolete timer before adding a new row. A timer wake
    // alone must never close a queue whose reliable row already left.
    tokio::time::advance(Duration::from_millis(51)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1), expiry.as_mut())
            .await
            .is_err(),
        "an obsolete timer must stay pending through timer-driver progress"
    );

    tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
        .unwrap();
    assert!(futures_util::poll!(expiry.as_mut()).is_pending());
    tokio::time::advance(Duration::from_millis(99)).await;
    tokio::task::yield_now().await;
    assert!(
        futures_util::poll!(expiry.as_mut()).is_pending(),
        "the successor must receive its own enqueue-age budget"
    );
    tokio::time::timeout(Duration::from_millis(2), expiry)
        .await
        .expect("the fresh successor must eventually expire");
    assert_eq!(message_id(&rx.try_recv().unwrap()), 2);
}

/// #1941: a reliable row behind a resident reliable row cannot move the
/// oldest reliable age, so it must not wake the sojourn watcher. Only the
/// change from no resident reliable row to one does, on both lanes.
#[test]
fn only_the_first_resident_reliable_row_wakes_the_sojourn_watcher() {
    for version in [2, 3] {
        let (tx, mut rx) = channel(16, 4);
        tx.set_protocol_version(version);
        let notifications = |rx: &OutboundReceiver| {
            rx.shared
                .reliable_added_notifications
                .load(Ordering::Relaxed)
        };
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        assert_eq!(notifications(&rx), 1, "v{version}: none to some");
        for id in 2..=9 {
            tx.try_enqueue_data(data(id, DeliveryClass::Reliable, None, id))
                .unwrap();
        }
        assert_eq!(
            notifications(&rx),
            1,
            "v{version}: rows behind a resident row keep the oldest age"
        );
        for id in 1..=9 {
            assert_eq!(message_id(&rx.try_recv().unwrap()), id);
        }
        let drained = rx.try_recv();
        assert!(matches!(drained, Err(TryReceiveError::Empty)));
        assert_eq!(rx.oldest_reliable_enqueued_at(), None);
        tx.try_enqueue_data(data(10, DeliveryClass::Reliable, None, 10))
            .unwrap();
        assert_eq!(notifications(&rx), 2, "v{version}: none to some again");
    }
}

/// #2018: while the sojourn watcher waits on a resident row's deadline,
/// an admission cannot move that deadline earlier, so it takes no wake.
/// The watcher still closes on time for the row that stays.
#[tokio::test(start_paused = true)]
async fn a_sojourn_watcher_on_a_deadline_takes_no_wake_per_admission() {
    let (tx, mut rx) = channel(16, 4);
    tx.set_protocol_version(3);
    let wakes = |rx: &OutboundReceiver| rx.shared.reliable_added_wakes.load(Ordering::Relaxed);
    let mut expiry = Box::pin(rx.reliable_sojourn_expired(Duration::from_millis(100)));
    assert!(futures_util::poll!(expiry.as_mut()).is_pending());
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    assert_eq!(
        wakes(&rx),
        1,
        "the watcher waits for an admission, so the first one wakes it"
    );
    assert!(futures_util::poll!(expiry.as_mut()).is_pending());
    // Each row leaves after 10 ms and the next one arrives at once: a
    // healthy stream, far below the budget, for 4 budgets.
    for id in 2..=40 {
        tokio::time::advance(Duration::from_millis(10)).await;
        assert!(futures_util::poll!(expiry.as_mut()).is_pending());
        assert_eq!(message_id(&rx.try_recv().unwrap()), id - 1);
        tx.try_enqueue_data(data(id, DeliveryClass::Reliable, None, id))
            .unwrap();
    }
    assert_eq!(
        wakes(&rx),
        1,
        "admissions behind a deadline timer must not wake the watcher"
    );
    // The last row stays: it expires one budget after its admission, not
    // at a removed row's deadline.
    let admitted = Instant::now();
    tokio::time::advance(Duration::from_millis(99)).await;
    assert!(futures_util::poll!(expiry.as_mut()).is_pending());
    tokio::time::timeout(Duration::from_millis(2), expiry)
        .await
        .expect("the resident row must expire");
    assert_eq!(Instant::now(), admitted + Duration::from_millis(100));
}

/// #2018: a pop wakes capacity waiters only while a producer waits, and a
/// waiting producer still wakes.
#[tokio::test]
async fn pops_notify_capacity_only_while_a_producer_waits() {
    let (tx, mut rx) = channel(2, 2);
    tx.set_protocol_version(3);
    let notifications =
        |rx: &OutboundReceiver| rx.shared.capacity_notifications.load(Ordering::Relaxed);
    for id in 1..=20 {
        tx.try_enqueue_data(data(id, DeliveryClass::Reliable, None, id))
            .unwrap();
        assert_eq!(message_id(&rx.try_recv().unwrap()), id);
    }
    assert_eq!(
        notifications(&rx),
        0,
        "no producer waits, so no pop notifies"
    );

    rx.shared.state().active_room = Some(RoomId::from_u128(2));
    tx.try_enqueue_data(data(21, DeliveryClass::Reliable, None, 21))
        .unwrap();
    tx.try_enqueue_data(data(22, DeliveryClass::Reliable, None, 22))
        .unwrap();
    let mut parked =
        Box::pin(tx.enqueue_data_scoped(data(23, DeliveryClass::Reliable, None, 23), 0));
    assert!(futures_util::poll!(parked.as_mut()).is_pending());
    assert_eq!(rx.shared.capacity_waiters.load(Ordering::SeqCst), 1);
    assert_eq!(message_id(&rx.try_recv().unwrap()), 21);
    assert_eq!(notifications(&rx), 1, "the pop wakes the waiting producer");
    let outcome = tokio::time::timeout(Duration::from_secs(1), parked)
        .await
        .expect("the pop wakes the parked producer")
        .expect("the woken producer enqueues");
    assert!(outcome.enqueued);
    assert_eq!(
        rx.shared.capacity_waiters.load(Ordering::SeqCst),
        0,
        "a finished wait is no longer counted"
    );

    // A canceled wait is no longer counted either.
    let mut canceled =
        Box::pin(tx.enqueue_data_scoped(data(24, DeliveryClass::Reliable, None, 24), 0));
    assert!(futures_util::poll!(canceled.as_mut()).is_pending());
    assert_eq!(rx.shared.capacity_waiters.load(Ordering::SeqCst), 1);
    drop(canceled);
    assert_eq!(rx.shared.capacity_waiters.load(Ordering::SeqCst), 0);
}

/// #1941: a receive with an item ready registers no waiter. A receive on
/// an empty queue still registers one, and the next enqueue wakes it.
#[tokio::test]
async fn receive_registers_a_waiter_only_on_an_empty_queue() {
    let (tx, mut rx) = channel(16, 4);
    tx.set_protocol_version(3);
    let registrations =
        |rx: &OutboundReceiver| rx.shared.item_waiter_registrations.load(Ordering::Relaxed);
    for id in 1..=4 {
        tx.try_enqueue_data(data(id, DeliveryClass::Reliable, None, id))
            .unwrap();
    }
    for id in 1..=2 {
        let item = rx.recv().await.unwrap().unwrap();
        assert_eq!(message_id(&item), id);
    }
    for id in 3..=4 {
        let item = rx.recv_batched(1, Duration::ZERO).await.unwrap().unwrap();
        assert_eq!(message_id(&item), id);
    }
    assert_eq!(registrations(&rx), 0, "ready items need no waiter");
    let mut waiting = Box::pin(rx.recv());
    assert!(futures_util::poll!(waiting.as_mut()).is_pending());
    tx.try_enqueue_data(data(5, DeliveryClass::Reliable, None, 5))
        .unwrap();
    let item = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("the enqueue wakes the waiting receive")
        .unwrap()
        .unwrap();
    assert_eq!(message_id(&item), 5);
    assert!(registrations(&rx) >= 1, "an empty queue registers a waiter");
}

/// #1941: a receive tries the queue before it registers a waiter, so it
/// must try again after it registers. The last sender drops in that gap
/// and wakes no waiter (`notify_waiters` stores no permit), so only the
/// second try sees the closed queue.
#[tokio::test]
async fn receive_sees_a_close_between_its_first_try_and_its_waiter() {
    for batched in [false, true] {
        let (tx, mut rx) = channel(16, 4);
        tx.set_protocol_version(3);
        tx.drop_before_item_waiter_for_test();
        let received = if batched {
            tokio::time::timeout(Duration::from_secs(5), rx.recv_batched(4, Duration::ZERO)).await
        } else {
            tokio::time::timeout(Duration::from_secs(5), rx.recv()).await
        };
        assert!(
            matches!(received, Ok(Ok(None))),
            "batched={batched}: the receive must end, not wait for a wakeup"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn reliable_sojourn_watcher_includes_rows_behind_generation_barriers() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
        .unwrap();
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    let expiry = rx.reliable_sojourn_expired(Duration::from_millis(100));
    tokio::time::timeout(Duration::from_millis(102), expiry)
        .await
        .expect("a future-generation reliable row must retain its enqueue-age bound");
    assert!(
        rx.try_recv().unwrap().transition_barrier,
        "watching expiry must preserve the transition barrier"
    );
    assert_eq!(message_id(&rx.try_recv().unwrap()), 1);
}

#[tokio::test(start_paused = true)]
async fn reliable_sojourn_watcher_stale_timer_does_not_expire_fresh_resident_row() {
    let (tx, mut rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    let mut expiry = Box::pin(rx.reliable_sojourn_expired(Duration::from_millis(100)));
    assert!(futures_util::poll!(expiry.as_mut()).is_pending());
    tokio::time::advance(Duration::from_millis(50)).await;
    assert_eq!(message_id(&rx.try_recv().unwrap()), 1);
    tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
        .unwrap();
    tokio::time::advance(Duration::from_millis(51)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1), expiry.as_mut())
            .await
            .is_err(),
        "the removed row's timer must not expire its fresh successor"
    );
    tokio::time::advance(Duration::from_millis(47)).await;
    assert!(futures_util::poll!(expiry.as_mut()).is_pending());
    tokio::time::timeout(Duration::from_millis(2), expiry)
        .await
        .expect("the successor expires at its own absolute deadline");
}

#[tokio::test(start_paused = true)]
async fn reliable_sojourn_watcher_keeps_zero_and_overflow_budgets_inert() {
    for budget in [Duration::ZERO, Duration::from_secs(u64::MAX)] {
        let (tx, rx) = channel(4, 4);
        tx.set_protocol_version(3);
        let mut expiry = Box::pin(rx.reliable_sojourn_expired(budget));
        assert!(futures_util::poll!(expiry.as_mut()).is_pending());
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(60), expiry)
                .await
                .is_err(),
            "budget {budget:?} must not become an immediate reliable expiry"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn reliable_sojourn_watcher_enqueue_at_expiry_cannot_refresh_oldest_age() {
    let (tx, rx) = channel(4, 4);
    tx.set_protocol_version(3);
    tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
        .unwrap();
    let mut expiry = Box::pin(rx.reliable_sojourn_expired(Duration::from_millis(100)));
    assert!(futures_util::poll!(expiry.as_mut()).is_pending());
    tokio::time::advance(Duration::from_millis(100)).await;
    tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
        .unwrap();
    tokio::time::timeout(Duration::from_millis(2), expiry)
        .await
        .expect("a simultaneous enqueue must not reset the overdue row's deadline");
    assert_eq!(rx.len(), 2, "the watcher must leave queue ownership intact");
}
/// Compare the cache with all resident lanes through loss, cancellation and generation changes.
#[tokio::test(start_paused = true)]
async fn reliable_deadline_cache_survives_lossy_mutation_and_receive_cancellation() {
    fn check(rx: &OutboundReceiver) {
        let state = rx.shared.state();
        let expected = [&state.legacy, &state.control, &state.data, &state.barriers]
            .into_iter()
            .flatten()
            .filter(|row| row.class() == Some(DeliveryClass::Reliable))
            .map(|row| row.enqueued_at)
            .min();
        assert_eq!(oldest_reliable_enqueued_at(&state), expected);
    }
    for version in [2, 3] {
        for batched in [false, true] {
            let (tx, mut rx) = channel(3, 16);
            tx.set_protocol_version(version);
            for (seq, class, key) in [
                (1, DeliveryClass::Reliable, None),
                (2, DeliveryClass::Volatile, None),
                (3, DeliveryClass::Latest, Some(10)),
            ] {
                tx.try_enqueue_data(data(seq, class, key, seq)).unwrap();
                check(&rx);
                tokio::time::advance(Duration::from_micros(1)).await;
            }
            if version == 3 {
                tx.try_enqueue_data(data(4, DeliveryClass::Latest, Some(10), 4))
                    .unwrap();
                check(&rx);
                tx.try_enqueue_data(data(5, DeliveryClass::Latest, Some(11), 5))
                    .unwrap();
                check(&rx);
                let counters = rx.shared.state().delivery_counters();
                assert_eq!(counters.latest.superseded, 1);
                assert_eq!(counters.volatile.dropped, 1);
            }
            while !rx.is_empty() {
                check(&rx);
                let selected = if batched {
                    rx.recv_batched(16, Duration::ZERO).await.unwrap().unwrap()
                } else {
                    rx.recv().await.unwrap().unwrap()
                };
                check(&rx);
                // A writer can discard its selected frame without restoring resident debt.
                drop(selected);
            }
            {
                let waiting = async {
                    if batched {
                        rx.recv_batched(16, Duration::ZERO).await
                    } else {
                        rx.recv().await
                    }
                };
                tokio::pin!(waiting);
                assert!(futures_util::poll!(&mut waiting).is_pending());
            }
            check(&rx);
            tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
                .unwrap();
            tx.try_enqueue_data(data(6, DeliveryClass::Reliable, None, 6))
                .unwrap();
            check(&rx);
            while !rx.is_empty() {
                let selected = if batched {
                    rx.recv_batched(16, Duration::ZERO).await.unwrap().unwrap()
                } else {
                    rx.recv().await.unwrap().unwrap()
                };
                drop(selected);
                check(&rx);
            }
            assert_eq!(rx.oldest_reliable_enqueued_at(), None);
        }
    }
}
mod deadline_scan_cost {
    use super::*;

    /// Bound production deadline-scan work while preserving exact frame order and timestamps.
    #[tokio::test(start_paused = true)]
    async fn live_writer_deadline_lookups_do_linear_work_across_lossy_backlogs() {
        const DEPTH: usize = 1_024;
        for mode in [
            "volatile",
            "latest",
            "reliable",
            "lossy_prefix",
            "alternating",
        ] {
            for batched in [false, true] {
                let (tx, mut rx) = channel(DEPTH, 4);
                tx.set_protocol_version(3);
                let mut reliable_deadlines = std::collections::VecDeque::new();
                for seq in 1..=u64::try_from(DEPTH).unwrap() {
                    let class = match mode {
                        "latest" => DeliveryClass::Latest,
                        "reliable" => DeliveryClass::Reliable,
                        "lossy_prefix" if seq == u64::try_from(DEPTH).unwrap() => {
                            DeliveryClass::Reliable
                        }
                        "alternating" if seq % 2 == 0 => DeliveryClass::Reliable,
                        _ => DeliveryClass::Volatile,
                    };
                    let key =
                        (class == DeliveryClass::Latest).then_some(u32::try_from(seq).unwrap());
                    if class == DeliveryClass::Reliable {
                        reliable_deadlines.push_back((seq, Instant::now()));
                    }
                    tx.try_enqueue_data(data(seq, class, key, seq)).unwrap();
                    tokio::time::advance(Duration::from_micros(1)).await;
                }
                for seq in 1..=u64::try_from(DEPTH).unwrap() {
                    let expected = reliable_deadlines.front().map(|(_, deadline)| *deadline);
                    assert_eq!(rx.oldest_reliable_enqueued_at(), expected);
                    let item = if batched {
                        rx.recv_batched(32, Duration::ZERO).await.unwrap().unwrap()
                    } else {
                        rx.try_recv().unwrap()
                    };
                    assert_eq!(message_id(&item), seq);
                    if reliable_deadlines
                        .front()
                        .is_some_and(|(reliable_seq, _)| *reliable_seq == seq)
                    {
                        reliable_deadlines.pop_front();
                    }
                }
                assert!(reliable_deadlines.is_empty());
                assert_eq!(rx.oldest_reliable_enqueued_at(), None);
                let visits = rx.shared.state().reliable_scan_visits.get();
                println!("RELIABLE_DEADLINE_SCAN mode={mode} batched={batched} depth={DEPTH} visits={visits}");
                assert!(
                    visits <= 2 * DEPTH,
                    "{mode} batched={batched}: deadline scans must be linear, got {visits}"
                );
            }
        }
    }
}

/// Keep receiver EOF independent of metrics observation ownership.
#[tokio::test]
async fn queue_observers_do_not_keep_producers_open() {
    let (sender, mut receiver) = channel(4, 4);
    let observer = sender.observer();
    sender.try_enqueue_control(message(1)).unwrap();
    drop(sender);
    assert_eq!(observer.depth_and_oldest().0, 1);
    assert_eq!(message_id(&receiver.recv().await.unwrap().unwrap()), 1);
    let end = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("observers must not extend the producer lifetime")
        .unwrap();
    assert!(end.is_none());
    assert_eq!(observer.depth_and_oldest(), (0, None));
}

pub(crate) fn correlated_transition_cases(
) -> Vec<(&'static str, Arc<ServerMessage>, Option<RoomId>)> {
    let operation_id = uuid::Uuid::from_u128(1);
    let room_id = RoomId::from_u128(2);
    let player_id = PlayerId::from_u128(3);
    let correlated = |result| {
        Arc::new(ServerMessage::RoomOperationResult {
            operation_id,
            result: Box::new(result),
        })
    };

    vec![
        (
            "correlated room join",
            correlated(crate::protocol::RoomOperationResult::RoomJoined(Box::new(
                crate::protocol::RoomJoinedPayload {
                    room_id,
                    room_code: "ABC123".to_string(),
                    player_id,
                    game_name: "game".to_string(),
                    max_players: 4,
                    supports_authority: true,
                    current_players: Vec::new(),
                    is_authority: true,
                    lobby_state: crate::protocol::LobbyState::Lobby,
                    ready_players: Vec::new(),
                    relay_type: "matchbox".to_string(),
                    current_spectators: Vec::new(),
                    ice_servers: Vec::new(),
                    reconnection_token: None,
                },
            ))),
            Some(room_id),
        ),
        (
            "correlated room leave",
            correlated(crate::protocol::RoomOperationResult::RoomLeft),
            None,
        ),
        (
            "correlated reconnect",
            correlated(crate::protocol::RoomOperationResult::Reconnected(Box::new(
                crate::protocol::ReconnectedPayload {
                    room_id,
                    room_code: "ABC123".to_string(),
                    player_id,
                    game_name: "game".to_string(),
                    max_players: 4,
                    supports_authority: true,
                    current_players: Vec::new(),
                    is_authority: true,
                    lobby_state: crate::protocol::LobbyState::Lobby,
                    ready_players: Vec::new(),
                    relay_type: "matchbox".to_string(),
                    current_spectators: Vec::new(),
                    ice_servers: Vec::new(),
                    missed_events: Vec::new(),
                    replay: None,
                    sender_watermarks: Vec::new(),
                    reconnection_token: None,
                },
            ))),
            Some(room_id),
        ),
        (
            "correlated spectator join",
            correlated(crate::protocol::RoomOperationResult::SpectatorJoined(
                Box::new(crate::protocol::SpectatorJoinedPayload {
                    room_id,
                    room_code: "ABC123".to_string(),
                    spectator_id: player_id,
                    game_name: "game".to_string(),
                    current_players: Vec::new(),
                    current_spectators: Vec::new(),
                    lobby_state: crate::protocol::LobbyState::Lobby,
                    reason: Some(crate::protocol::SpectatorStateChangeReason::Joined),
                }),
            )),
            Some(room_id),
        ),
        (
            "correlated spectator leave",
            correlated(crate::protocol::RoomOperationResult::SpectatorLeft {
                room_id: Some(room_id),
                room_code: Some("ABC123".to_string()),
                reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
                current_spectators: Vec::new(),
            }),
            None,
        ),
    ]
}

impl DeliveryMessage {
    pub(crate) fn shares_message_arc_with(&self, expected: &Arc<ServerMessage>) -> bool {
        match &self.storage {
            DeliveryMessageStorage::Separate { message, .. } => Arc::ptr_eq(message, expected),
            DeliveryMessageStorage::Coowned(_) => false,
        }
    }

    pub(crate) fn shares_relay_carrier_with(&self, expected: &Self) -> bool {
        match (&self.storage, &expected.storage) {
            (DeliveryMessageStorage::Coowned(left), DeliveryMessageStorage::Coowned(right)) => {
                Arc::ptr_eq(left, right)
            }
            (
                DeliveryMessageStorage::Separate {
                    message: left_message,
                    relay_frame_cache: left_cache,
                },
                DeliveryMessageStorage::Separate {
                    message: right_message,
                    relay_frame_cache: right_cache,
                },
            ) => {
                Arc::ptr_eq(left_message, right_message)
                    && matches!(
                        (left_cache, right_cache),
                        (Some(left), Some(right)) if Arc::ptr_eq(left, right)
                    )
            }
            _ => false,
        }
    }
}

impl QueuedOutbound {
    pub(crate) fn test_control(message: Arc<ServerMessage>) -> Self {
        Self {
            payload: OutboundPayload::Message(message),
            delivery_class: None,
            metadata: None,
            enqueued_at: Instant::now(),
            generation: 0,
            transition_barrier: false,
        }
    }
}

impl OutboundSender {
    /// Resident item count and oldest enqueue instant across every lane,
    /// read in one pass under the shared state lock — the connection's
    /// sender-half view for the scrape-time queue-depth/age gauges.
    /// Observability only; never a deadline input.
    pub(crate) fn depth_and_oldest(&self) -> (usize, Option<Instant>) {
        self.shared.depth_and_oldest()
    }

    /// Park this sender until the next receive finds the queue empty on its
    /// first try; the receive drops it before it registers a waiter (#1941).
    fn drop_before_item_waiter_for_test(self) {
        let shared = Arc::clone(&self.shared);
        *shared
            .drop_before_item_waiter
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(self);
    }

    /// Observe the next scrape before it waits for queue state.
    pub(crate) fn sample_started_for_test(&self, started: std::sync::mpsc::Sender<()>) {
        *self.shared.sample_started.lock().unwrap() = Some(started);
    }

    /// Keep queue state held while a test drives independent registry work.
    pub(crate) fn with_state_locked_for_test(&self, action: impl FnOnce()) {
        let _state = self.shared.state();
        action();
    }

    pub fn is_closed(&self) -> bool {
        !self.shared.state().accepting()
    }

    pub fn try_enqueue_data(
        &self,
        data: OutboundData,
    ) -> Result<EnqueueOutcome, TryEnqueueError<OutboundData>> {
        self.try_enqueue_data_inner(data, None, None)
    }

    pub fn try_reserve_control(&self) -> Result<OutboundPermit, ReserveError> {
        let lane = if self.shared.v3() {
            Lane::Control
        } else {
            Lane::Legacy
        };
        self.try_reserve(lane, None)
    }

    /// Queue a counter-only report with the current cumulative snapshot.
    /// Dequeue only raises that snapshot to the prior wire watermark, keeping
    /// reports monotonic without attributing later queue activity to this one.
    pub fn try_enqueue_report_snapshot(&self) -> Result<EnqueueOutcome, ReserveError> {
        let mut state = self.shared.state();
        if !state.accepting() {
            return Err(ReserveError::Closed);
        }
        if !self.shared.has_capacity(&state, Lane::Control) {
            return Err(ReserveError::Full(self.full_witness(Lane::Control)));
        }
        enqueue_delivery_report(&mut state, Vec::new());
        drop(state);
        self.shared.wake_receiver();
        Ok(EnqueueOutcome::ENQUEUED)
    }
}

impl OutboundPermit {
    pub fn send_control(
        mut self,
        message: Arc<ServerMessage>,
    ) -> Result<EnqueueOutcome, Arc<ServerMessage>> {
        self.send_control_inner(message, None)
    }
}

impl OutboundReceiver {
    /// A sender used only by an explicitly armed socket writer test gate.
    pub(crate) fn sender_for_test(&self) -> OutboundSender {
        let mut state = self.shared.state();
        state.sender_count = state.sender_count.saturating_add(1);
        drop(state);
        OutboundSender {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Oldest timestamp still resident in any queue lane. The control lane is
    /// not timestamp-FIFO because fresh control is inserted ahead of a trailing
    /// causal delivery report, so inspect every resident item rather than only
    /// each lane's front. Reliable-lane age (among the writer's per-class
    /// deadline policies) drives the slow-consumer sojourn close; a parked
    /// report's age stays observability only — its own write expires by write
    /// progress, not queue age. Test-only: the production scrape reads the
    /// same walk through the connection's sender half.
    pub(crate) fn oldest_enqueued_at(&self) -> Option<Instant> {
        self.shared.state().depth_and_oldest().1
    }
}

impl From<Arc<ServerMessage>> for QueuedOutbound {
    fn from(message: Arc<ServerMessage>) -> Self {
        Self::test_control(message)
    }
}
