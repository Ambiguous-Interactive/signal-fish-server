use super::*;

#[test]
fn recorder_emits_ordered_self_describing_jsonl() {
    let recorder = DeliveryTraceRecorder::new("case-1", 2).expect("valid recorder");
    let message = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let delivery = recorder.begin_delivery(&message);
    recorder.record(DeliveryTraceAction::SendFast, Some(delivery), None);
    let write = recorder
        .start_write(&message, false)
        .expect("correlated traced write");
    recorder.finish_write(write, false);

    let mut bytes = Vec::new();
    recorder
        .write_jsonl_to(&mut bytes)
        .expect("serialize trace");
    let records = String::from_utf8(bytes).expect("JSONL is UTF-8");
    let lines: Vec<serde_json::Value> = records
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid JSON record"))
        .collect();

    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0]["kind"], "header");
    assert_eq!(lines[0]["queue_capacity"], 2);
    assert_eq!(lines[1]["action"], "SendFast");
    assert_eq!(lines[1]["delivery_id"], 1);
    assert_eq!(lines[2]["seq"], 2);
    assert_eq!(lines[4]["kind"], "footer");
    assert_eq!(lines[4]["event_count"], 3);
}

#[test]
fn recorder_rejects_overlapping_enqueue_dequeue_instead_of_misordering() {
    let recorder = DeliveryTraceRecorder::new("race", 1).expect("valid recorder");
    let message = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let delivery = recorder.begin_delivery(&message);
    assert_eq!(recorder.start_write(&message, false), None);
    recorder.record(DeliveryTraceAction::SendFast, Some(delivery), None);
    // The overlapping label ends the projection: a tail enqueue observed
    // at the projected capacity boundary passes through verbatim instead
    // of stacking a second guard label onto the raw tail.
    let tail = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let tail_delivery = recorder.begin_delivery(&tail);
    recorder.record(DeliveryTraceAction::SendFast, Some(tail_delivery), None);

    let mut bytes = Vec::new();
    recorder
        .write_jsonl_to(&mut bytes)
        .expect("serialize trace");
    let output = String::from_utf8(bytes).expect("UTF-8 trace");
    assert!(output.contains("overlapping-enqueue-dequeue"));
    assert!(!output.contains("WriterStart"));
    assert_eq!(
        output.matches("\"action\":\"Unsupported\"").count(),
        1,
        "exactly one divergence label; the tail must pass through unprojected: {output}"
    );
    assert!(
        output.contains(&format!(
            "\"action\":\"SendFast\",\"delivery_id\":{tail_delivery}}}"
        )),
        "the tail outcome must be recorded verbatim: {output}"
    );
}

#[test]
fn recorder_rejects_enqueue_observed_before_capacity_freeing_dequeue() {
    for parked in [false, true] {
        let recorder =
            DeliveryTraceRecorder::new(if parked { "late-parked" } else { "late-fast" }, 1)
                .expect("valid recorder");
        let first = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
        let first_delivery = recorder.begin_delivery(&first);
        recorder.record(DeliveryTraceAction::SendFast, Some(first_delivery), None);

        let second = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
        let second_delivery = recorder.begin_delivery(&second);
        if parked {
            recorder.record(DeliveryTraceAction::SendFull, Some(second_delivery), None);
        }
        recorder.record(
            if parked {
                DeliveryTraceAction::ParkedEnqueue
            } else {
                DeliveryTraceAction::SendFast
            },
            Some(second_delivery),
            None,
        );

        let mut bytes = Vec::new();
        recorder
            .write_jsonl_to(&mut bytes)
            .expect("serialize trace");
        let output = String::from_utf8(bytes).expect("UTF-8 trace");
        assert!(output.contains("enqueue-completed-before-dequeue-observed"));
        assert_eq!(output.matches("\"action\":\"SendFast\"").count(), 1);
        assert!(!output.contains("ParkedEnqueue"));
    }
}

#[test]
fn recorder_labels_full_observed_outside_the_projected_full_boundary() {
    // The inverse enqueue overlap: the physically-filling enqueue's
    // success record lands after another producer's Full observation, or
    // after a subsequent dequeue observation. The projected queue is
    // below capacity when the Full is recorded, so emitting SendFull
    // would fail the model's exact-full guard and read as an
    // implementation occupancy bug instead of an observation-order race.
    for (trace_id, dequeue_observed_first) in [
        ("late-full-before-enqueue", false),
        ("late-full-after-dequeue", true),
    ] {
        let recorder = DeliveryTraceRecorder::new(trace_id, 1).expect("valid recorder");
        let first = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
        let filling = recorder.begin_delivery(&first);
        let second = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
        let full = recorder.begin_delivery(&second);
        if dequeue_observed_first {
            recorder.record(DeliveryTraceAction::SendFast, Some(filling), None);
            assert_eq!(recorder.start_write(&first, false), Some(filling));
        }
        recorder.record(DeliveryTraceAction::SendFull, Some(full), None);
        if !dequeue_observed_first {
            recorder.record(DeliveryTraceAction::SendFast, Some(filling), None);
        }
        // The race label ends the projection: a tail outcome that would
        // trip a projected-boundary guard (capacity at a full projection,
        // or the exact-full guard below it) passes through verbatim
        // instead of stacking a second guard label onto the raw tail.
        let tail = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
        let tail_delivery = recorder.begin_delivery(&tail);
        let tail_action = if dequeue_observed_first {
            recorder.record(DeliveryTraceAction::SendFull, Some(tail_delivery), None);
            "SendFull"
        } else {
            recorder.record(DeliveryTraceAction::SendFast, Some(tail_delivery), None);
            "SendFast"
        };

        let mut bytes = Vec::new();
        recorder
            .write_jsonl_to(&mut bytes)
            .expect("serialize trace");
        let output = String::from_utf8(bytes).expect("UTF-8 trace");
        assert!(
            output.contains("full-observation-order-race"),
            "{trace_id}: unlabeled SendFull divergence: {output}"
        );
        assert_eq!(
            output.matches("\"action\":\"Unsupported\"").count(),
            1,
            "{trace_id}: exactly one divergence label; the tail must pass through \
             unprojected: {output}"
        );
        // The only verbatim SendFull allowed is the post-divergence tail
        // of the dequeue-first branch; the raced Full itself must never
        // appear outside the projected full boundary.
        assert_eq!(
            output.matches("\"action\":\"SendFull\"").count(),
            usize::from(dequeue_observed_first),
            "{trace_id}: unexpected verbatim SendFull: {output}"
        );
        assert!(
            output.contains(&format!(
                "\"action\":\"{tail_action}\",\"delivery_id\":{tail_delivery}}}"
            )),
            "{trace_id}: the tail outcome must be recorded verbatim: {output}"
        );
    }
}

#[test]
fn divergence_label_ends_projection_instead_of_cascading_ghost_labels() {
    // The parked producer's retry after a full-observation-order-race:
    // stripping the raced attempt's correlation used to let the verbatim
    // ParkedEnqueue push an uncorrelated ghost into the projected queue,
    // so the writer's dequeue of it was mislabeled untraced and the next
    // innocent write cascaded a FIFO-divergence label. One precise label
    // plus a verbatim attributed tail is the diagnostic contract.
    let recorder = DeliveryTraceRecorder::new("diverged-full-race", 1).expect("valid recorder");
    let first = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let filling = recorder.begin_delivery(&first);
    recorder.record(DeliveryTraceAction::SendFast, Some(filling), None);
    assert_eq!(recorder.start_write(&first, false), Some(filling));
    recorder.finish_write(filling, false);

    let parked = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let parked_delivery = recorder.begin_delivery(&parked);
    recorder.record(DeliveryTraceAction::SendFull, Some(parked_delivery), None);
    recorder.record(
        DeliveryTraceAction::ParkedEnqueue,
        Some(parked_delivery),
        None,
    );
    assert_eq!(recorder.start_write(&parked, false), Some(parked_delivery));
    recorder.finish_write(parked_delivery, false);

    let third = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let third_delivery = recorder.begin_delivery(&third);
    recorder.record(DeliveryTraceAction::SendFast, Some(third_delivery), None);
    assert_eq!(recorder.start_write(&third, false), Some(third_delivery));
    recorder.finish_write(third_delivery, false);

    let mut bytes = Vec::new();
    recorder
        .write_jsonl_to(&mut bytes)
        .expect("serialize trace");
    let output = String::from_utf8(bytes).expect("UTF-8 trace");
    assert!(
        output.contains("full-observation-order-race"),
        "the race must keep its precise label: {output}"
    );
    assert_eq!(
        output.matches("\"action\":\"Unsupported\"").count(),
        1,
        "exactly one divergence label; no cascading imprecise labels: {output}"
    );
    assert_eq!(
        output.matches("\"action\":\"ParkedEnqueue\"").count(),
        1,
        "the parked retry stays visible verbatim: {output}"
    );
    for ghost_detail in [
        "untraced-v2-queue-item",
        "enqueue-observation-order-diverged-from-fifo",
        "enqueue-completed-before-dequeue-observed",
    ] {
        assert!(
            !output.contains(ghost_detail),
            "{ghost_detail} must not cascade onto the post-divergence tail: {output}"
        );
    }
    assert_eq!(
        output.matches("\"action\":\"WriterStart\"").count(),
        3,
        "every physical write stays attributed after divergence: {output}"
    );
}

#[test]
fn late_enqueue_survives_divergence_with_correlation_intact() {
    // The enqueue-completed-before-dequeue-observed window: stripping the
    // physically-enqueued item's correlation used to make its writer
    // dequeue read as untraced hidden occupancy. Retaining correlation
    // keeps the write attributed on the diverged raw tail.
    let recorder = DeliveryTraceRecorder::new("diverged-late-enqueue", 1).expect("valid recorder");
    let first = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let first_delivery = recorder.begin_delivery(&first);
    recorder.record(DeliveryTraceAction::SendFast, Some(first_delivery), None);

    let late = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let late_delivery = recorder.begin_delivery(&late);
    recorder.record(DeliveryTraceAction::SendFast, Some(late_delivery), None);

    assert_eq!(recorder.start_write(&first, false), Some(first_delivery));
    recorder.finish_write(first_delivery, false);
    assert_eq!(recorder.start_write(&late, false), Some(late_delivery));
    recorder.finish_write(late_delivery, false);

    let state = recorder
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert!(
        !state.recorded_queue.contains(&late_delivery),
        "the diverged projection must not claim the late enqueue's occupancy"
    );
    let unsupported = state
        .events
        .iter()
        .filter(|event| event.action == DeliveryTraceAction::Unsupported)
        .count();
    assert_eq!(unsupported, 1, "exactly one divergence label");
    assert!(
        state
            .events
            .iter()
            .any(|event| event.action == DeliveryTraceAction::WriterStart
                && event.delivery_id == Some(late_delivery)),
        "the late enqueue's physical write must stay attributed"
    );
}

#[test]
fn recorder_rejects_open_queue_outcomes_observed_after_queue_close() {
    for action in [
        DeliveryTraceAction::SendFast,
        DeliveryTraceAction::SendFull,
        DeliveryTraceAction::ParkedEnqueue,
        DeliveryTraceAction::GraceExpired,
    ] {
        let recorder = DeliveryTraceRecorder::new("late-open-outcome", 1).expect("valid recorder");
        let message = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
        let filler = recorder.begin_delivery(&message);
        recorder.record(DeliveryTraceAction::SendFast, Some(filler), None);
        let delivery = recorder.begin_delivery(&message);
        if matches!(
            action,
            DeliveryTraceAction::ParkedEnqueue | DeliveryTraceAction::GraceExpired
        ) {
            // Stage the parked sender at the projected full boundary so
            // the parking SendFull itself stays replayable.
            recorder.record(DeliveryTraceAction::SendFull, Some(delivery), None);
        }
        recorder.record(DeliveryTraceAction::LifecycleClose, None, None);
        recorder.queue_closed();
        recorder.record(action, Some(delivery), None);
        // The race label ends the projection: a tail enqueue passes
        // through verbatim instead of stacking a second guard label.
        let tail = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
        let tail_delivery = recorder.begin_delivery(&tail);
        recorder.record(DeliveryTraceAction::SendFast, Some(tail_delivery), None);

        let state = recorder
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let race = state
            .events
            .iter()
            .find(|event| event.action == DeliveryTraceAction::Unsupported)
            .expect("race marker");
        assert_eq!(race.detail, Some("queue-close-observation-order-race"));
        // The race label retains correlation, so the diverged raw tail
        // can still attribute the attempt's write instead of mislabeling
        // it untraced.
        assert!(state.attempt_messages.contains_key(&delivery));
        let mut bytes = Vec::new();
        drop(state);
        recorder
            .write_jsonl_to(&mut bytes)
            .expect("serialize trace");
        let output = String::from_utf8(bytes).expect("UTF-8 trace");
        assert_eq!(
            output.matches("\"action\":\"Unsupported\"").count(),
            1,
            "{action:?}: exactly one divergence label; the tail must pass through \
             unprojected: {output}"
        );
        assert!(
            output.contains(&format!(
                "\"action\":\"SendFast\",\"delivery_id\":{tail_delivery}}}"
            )),
            "{action:?}: the tail outcome must be recorded verbatim: {output}"
        );
    }
}

#[test]
fn recorder_rejects_closed_queue_outcomes_observed_before_queue_close() {
    for action in [
        DeliveryTraceAction::SendChannelClosed,
        DeliveryTraceAction::ParkedChannelClosed,
    ] {
        let recorder =
            DeliveryTraceRecorder::new("early-closed-outcome", 1).expect("valid recorder");
        let message = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
        let filler = recorder.begin_delivery(&message);
        recorder.record(DeliveryTraceAction::SendFast, Some(filler), None);
        let delivery = recorder.begin_delivery(&message);
        if action == DeliveryTraceAction::ParkedChannelClosed {
            // Stage the parked sender at the projected full boundary so
            // the parking SendFull itself stays replayable.
            recorder.record(DeliveryTraceAction::SendFull, Some(delivery), None);
        }
        recorder.record(action, Some(delivery), None);
        // The race label ends the projection: a tail enqueue passes
        // through verbatim instead of stacking a second guard label.
        let tail = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
        let tail_delivery = recorder.begin_delivery(&tail);
        recorder.record(DeliveryTraceAction::SendFast, Some(tail_delivery), None);

        let state = recorder
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let race = state
            .events
            .iter()
            .find(|event| event.action == DeliveryTraceAction::Unsupported)
            .expect("race marker");
        assert_eq!(race.detail, Some("queue-close-observation-order-race"));
        // Race labels retain correlation for the diverged raw tail.
        assert!(state.attempt_messages.contains_key(&delivery));
        let mut bytes = Vec::new();
        drop(state);
        recorder
            .write_jsonl_to(&mut bytes)
            .expect("serialize trace");
        let output = String::from_utf8(bytes).expect("UTF-8 trace");
        assert_eq!(
            output.matches("\"action\":\"Unsupported\"").count(),
            1,
            "{action:?}: exactly one divergence label; the tail must pass through \
             unprojected: {output}"
        );
        assert!(
            output.contains(&format!(
                "\"action\":\"SendFast\",\"delivery_id\":{tail_delivery}}}"
            )),
            "{action:?}: the tail outcome must be recorded verbatim: {output}"
        );
    }
}

#[test]
fn recorder_rejects_live_write_cancelled_by_close_before_final_flush() {
    let recorder = DeliveryTraceRecorder::new("cancelled-live-write", 2).expect("valid recorder");
    let first = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let first_delivery = recorder.begin_delivery(&first);
    recorder.record(DeliveryTraceAction::SendFast, Some(first_delivery), None);
    let second = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let second_delivery = recorder.begin_delivery(&second);
    recorder.record(DeliveryTraceAction::SendFast, Some(second_delivery), None);

    assert_eq!(recorder.start_write(&first, false), Some(first_delivery));
    recorder.record(DeliveryTraceAction::LifecycleClose, None, None);
    recorder.queue_closed();
    assert_eq!(
        recorder.start_write(&second, true),
        Some(second_delivery),
        "the recorder may continue collecting context after failing closed"
    );

    let state = recorder
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let unsupported = state
        .events
        .iter()
        .find(|event| event.action == DeliveryTraceAction::Unsupported)
        .expect("cancelled live write must fail closed");
    assert_eq!(unsupported.delivery_id, Some(first_delivery));
    assert_eq!(unsupported.detail, Some("live-write-cancelled-by-close"));
    assert!(
        state
            .events
            .iter()
            .position(|event| event.action == DeliveryTraceAction::Unsupported)
            < state
                .events
                .iter()
                .position(|event| event.action == DeliveryTraceAction::CloseFlushStart),
        "unsupported cancellation must precede final-flush replay events"
    );
}

#[test]
fn recorder_accepts_live_write_drained_before_final_flush() {
    let recorder = DeliveryTraceRecorder::new("drained-live-write", 2).expect("valid recorder");
    let first = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let first_delivery = recorder.begin_delivery(&first);
    recorder.record(DeliveryTraceAction::SendFast, Some(first_delivery), None);
    let second = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let second_delivery = recorder.begin_delivery(&second);
    recorder.record(DeliveryTraceAction::SendFast, Some(second_delivery), None);

    let live_write = recorder
        .start_write(&first, false)
        .expect("live write starts");
    recorder.finish_write(live_write, false);
    recorder.record(DeliveryTraceAction::LifecycleClose, None, None);
    recorder.queue_closed();
    let close_write = recorder
        .start_write(&second, true)
        .expect("close flush starts");
    recorder.finish_write(close_write, true);

    let state = recorder
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert!(
        state
            .events
            .iter()
            .all(|event| event.action != DeliveryTraceAction::Unsupported),
        "a completed live write must remain replayable across lifecycle close"
    );
}

/// Queue `count` traced Pong deliveries and return each message with its
/// delivery id.
fn queued_pongs(
    recorder: &DeliveryTraceRecorder,
    count: usize,
) -> Vec<(std::sync::Arc<crate::protocol::ServerMessage>, u64)> {
    (0..count)
        .map(|_| {
            let message = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
            let delivery = recorder.begin_delivery(&message);
            recorder.record(DeliveryTraceAction::SendFast, Some(delivery), None);
            (message, delivery)
        })
        .collect()
}

fn recorded(recorder: &DeliveryTraceRecorder) -> Vec<(DeliveryTraceAction, Option<u64>)> {
    recorder
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .events
        .iter()
        .map(|event| (event.action, event.delivery_id))
        .collect()
}

fn unsupported_details(recorder: &DeliveryTraceRecorder) -> Vec<&'static str> {
    recorder
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .events
        .iter()
        .filter(|event| event.action == DeliveryTraceAction::Unsupported)
        .filter_map(|event| event.detail)
        .collect()
}

/// #1928: a coalesced write starts with its first item, feeds the items
/// behind it, and drains every item in FIFO order after its one flush.
#[test]
fn recorder_traces_a_coalesced_write_in_fifo_order() {
    let recorder = DeliveryTraceRecorder::new("coalesced-write", 4).expect("valid recorder");
    let items = queued_pongs(&recorder, 3);

    let first = recorder
        .start_write(&items[0].0, false)
        .expect("first item starts");
    let second = recorder.feed_write(&items[1].0).expect("second item feeds");
    let third = recorder.feed_write(&items[2].0).expect("third item feeds");
    assert_eq!((first, second, third), (items[0].1, items[1].1, items[2].1));
    for delivery in [first, second, third] {
        recorder.finish_write(delivery, false);
    }

    assert!(unsupported_details(&recorder).is_empty());
    let writes: Vec<_> = recorded(&recorder).into_iter().skip(3).collect();
    assert_eq!(
        writes,
        vec![
            (DeliveryTraceAction::WriterStart, Some(first)),
            (DeliveryTraceAction::WriterFeed, Some(second)),
            (DeliveryTraceAction::WriterFeed, Some(third)),
            (DeliveryTraceAction::WriterDrain, Some(first)),
            (DeliveryTraceAction::WriterDrain, Some(second)),
            (DeliveryTraceAction::WriterDrain, Some(third)),
        ]
    );
}

/// The close select! runs only between polls, so a write in progress can
/// feed an item after another task requests the close. The trace models
/// no such feed, so the recorder fails closed, as it does for a live
/// start after a close request.
#[test]
fn recorder_rejects_a_feed_after_a_close_request() {
    let recorder = DeliveryTraceRecorder::new("feed-after-close", 4).expect("valid recorder");
    let items = queued_pongs(&recorder, 2);

    recorder
        .start_write(&items[0].0, false)
        .expect("first item starts");
    recorder.record(DeliveryTraceAction::LifecycleClose, None, None);

    assert_eq!(recorder.feed_write(&items[1].0), None);
    assert_eq!(
        unsupported_details(&recorder),
        vec!["live-feed-after-close-request"]
    );
    assert!(
        recorder
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .projection_diverged,
        "the write owns an item the projection lost, so the projection ends"
    );
}

/// A feed needs a live write that has not started to drain.
#[test]
fn recorder_rejects_a_feed_without_a_feeding_live_write() {
    for drain_first in [false, true] {
        let recorder = DeliveryTraceRecorder::new("feed-without-write", 4).expect("valid recorder");
        let items = queued_pongs(&recorder, 3);
        if drain_first {
            let first = recorder
                .start_write(&items[0].0, false)
                .expect("first item starts");
            recorder.feed_write(&items[1].0).expect("second item feeds");
            recorder.finish_write(first, false);
        }

        let fed = if drain_first {
            &items[2].0
        } else {
            &items[0].0
        };
        assert_eq!(
            recorder.feed_write(fed),
            None,
            "drain_first = {drain_first}"
        );
        assert_eq!(
            unsupported_details(&recorder),
            vec!["feed-without-feeding-live-write"],
            "drain_first = {drain_first}"
        );
    }
}

/// The items of one write drain in the order they joined it.
#[test]
fn recorder_rejects_an_out_of_order_drain() {
    let recorder = DeliveryTraceRecorder::new("out-of-order", 4).expect("valid recorder");
    let items = queued_pongs(&recorder, 2);
    recorder
        .start_write(&items[0].0, false)
        .expect("first item starts");
    let second = recorder.feed_write(&items[1].0).expect("second item feeds");

    recorder.finish_write(second, false);

    assert_eq!(
        unsupported_details(&recorder),
        vec!["write-finish-without-matching-start"]
    );
}

/// A close that cancels a coalesced write fails closed at QueueClose,
/// naming the write's first item, as for a one-item write.
#[test]
fn recorder_rejects_a_coalesced_write_cancelled_by_close() {
    let recorder = DeliveryTraceRecorder::new("cancelled-coalesced", 4).expect("valid recorder");
    let items = queued_pongs(&recorder, 2);
    let first = recorder
        .start_write(&items[0].0, false)
        .expect("first item starts");
    recorder.feed_write(&items[1].0).expect("second item feeds");

    recorder.record(DeliveryTraceAction::LifecycleClose, None, None);
    recorder.queue_closed();

    let state = recorder
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let unsupported = state
        .events
        .iter()
        .find(|event| event.action == DeliveryTraceAction::Unsupported)
        .expect("cancelled coalesced write must fail closed");
    assert_eq!(unsupported.delivery_id, Some(first));
    assert_eq!(unsupported.detail, Some("live-write-cancelled-by-close"));
    assert!(state.in_flight_writes.is_empty());
    assert_eq!(state.in_flight_phase, InFlightPhase::None);
}

/// After a divergence label, a feed is recorded raw with its surviving
/// correlation id, and no second label follows.
#[test]
fn recorder_records_raw_feeds_after_a_divergence() {
    let recorder = DeliveryTraceRecorder::new("raw-feed", 4).expect("valid recorder");
    let items = queued_pongs(&recorder, 2);

    assert_eq!(recorder.feed_write(&items[0].0), None);
    assert_eq!(recorder.feed_write(&items[1].0), Some(items[1].1));

    assert_eq!(
        unsupported_details(&recorder),
        vec!["feed-without-feeding-live-write"]
    );
    assert_eq!(
        recorded(&recorder).last(),
        Some(&(DeliveryTraceAction::WriterFeed, Some(items[1].1)))
    );
}

/// A drain must name the phase of the write that owns the item.
#[test]
fn recorder_rejects_a_drain_in_the_wrong_phase() {
    let live = DeliveryTraceRecorder::new("live-as-flush", 4).expect("valid recorder");
    let items = queued_pongs(&live, 1);
    let write = live
        .start_write(&items[0].0, false)
        .expect("live write starts");
    live.finish_write(write, true);
    assert_eq!(
        unsupported_details(&live),
        vec!["write-finish-without-matching-start"]
    );

    let flush = DeliveryTraceRecorder::new("flush-as-live", 4).expect("valid recorder");
    let items = queued_pongs(&flush, 1);
    flush.record(DeliveryTraceAction::LifecycleClose, None, None);
    flush.queue_closed();
    let write = flush
        .start_write(&items[0].0, true)
        .expect("close flush starts");
    flush.finish_write(write, false);
    assert_eq!(
        unsupported_details(&flush),
        vec!["write-finish-without-matching-start"]
    );
}

/// One bad drain ends the projection: the next drain is recorded raw,
/// without a second label.
#[test]
fn recorder_labels_an_out_of_order_drain_once() {
    let recorder = DeliveryTraceRecorder::new("one-label", 4).expect("valid recorder");
    let items = queued_pongs(&recorder, 3);
    recorder
        .start_write(&items[0].0, false)
        .expect("first item starts");
    let second = recorder.feed_write(&items[1].0).expect("second item feeds");
    let third = recorder.feed_write(&items[2].0).expect("third item feeds");

    recorder.finish_write(second, false);
    recorder.finish_write(third, false);

    assert_eq!(
        unsupported_details(&recorder),
        vec!["write-finish-without-matching-start"]
    );
    assert_eq!(
        recorded(&recorder).last(),
        Some(&(DeliveryTraceAction::WriterDrain, Some(third)))
    );
}

/// A new write never starts while another still owns items.
#[test]
fn recorder_rejects_a_write_start_with_a_write_in_flight() {
    let recorder = DeliveryTraceRecorder::new("start-in-flight", 4).expect("valid recorder");
    let items = queued_pongs(&recorder, 2);
    recorder
        .start_write(&items[0].0, false)
        .expect("first write starts");

    assert_eq!(recorder.start_write(&items[1].0, false), None);
    assert_eq!(
        unsupported_details(&recorder),
        vec!["write-start-with-write-in-flight"]
    );
}

#[test]
fn recorder_rejects_hidden_v2_queue_occupancy() {
    let recorder = DeliveryTraceRecorder::new("hidden", 2).expect("valid recorder");
    let untraced = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    assert_eq!(recorder.start_write(&untraced, false), None);
    // The untraced label ends the projection: a tail Full observed below
    // the projected boundary passes through verbatim instead of stacking
    // a second guard label onto the raw tail.
    let tail = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let tail_delivery = recorder.begin_delivery(&tail);
    recorder.record(DeliveryTraceAction::SendFull, Some(tail_delivery), None);

    let mut bytes = Vec::new();
    recorder
        .write_jsonl_to(&mut bytes)
        .expect("serialize trace");
    let output = String::from_utf8(bytes).expect("UTF-8 trace");
    assert!(output.contains("untraced-v2-queue-item"));
    assert_eq!(
        output.matches("\"action\":\"Unsupported\"").count(),
        1,
        "exactly one divergence label; the tail must pass through unprojected: {output}"
    );
    assert!(
        output.contains(&format!(
            "\"action\":\"SendFull\",\"delivery_id\":{tail_delivery}}}"
        )),
        "the tail outcome must be recorded verbatim: {output}"
    );
}

#[test]
fn recorder_ends_projection_at_the_fifo_divergence_label() {
    // Writing a message that is not the projected queue head diverges the
    // record order from the physical FIFO order. The projection ends at
    // the label, and a tail enqueue that would trip the projected
    // capacity guard passes through verbatim instead of stacking a
    // second label.
    let recorder = DeliveryTraceRecorder::new("fifo-divergence", 2).expect("valid recorder");
    let first = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let first_delivery = recorder.begin_delivery(&first);
    recorder.record(DeliveryTraceAction::SendFast, Some(first_delivery), None);
    let second = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let second_delivery = recorder.begin_delivery(&second);
    recorder.record(DeliveryTraceAction::SendFast, Some(second_delivery), None);

    assert_eq!(recorder.start_write(&second, false), None);

    let tail = std::sync::Arc::new(crate::protocol::ServerMessage::Pong);
    let tail_delivery = recorder.begin_delivery(&tail);
    recorder.record(DeliveryTraceAction::SendFast, Some(tail_delivery), None);

    let mut bytes = Vec::new();
    recorder
        .write_jsonl_to(&mut bytes)
        .expect("serialize trace");
    let output = String::from_utf8(bytes).expect("UTF-8 trace");
    assert!(output.contains("enqueue-observation-order-diverged-from-fifo"));
    assert_eq!(
        output.matches("\"action\":\"Unsupported\"").count(),
        1,
        "exactly one divergence label; the tail must pass through unprojected: {output}"
    );
    assert!(
        output.contains(&format!(
            "\"action\":\"SendFast\",\"delivery_id\":{tail_delivery}}}"
        )),
        "the tail outcome must be recorded verbatim: {output}"
    );
}

#[test]
fn recorder_rejects_invalid_headers() {
    for (trace_id, capacity, expected) in [
        ("", 1, "trace id"),
        ("unsafe id", 1, "trace id"),
        ("valid", 0, "queue capacity"),
    ] {
        let error = DeliveryTraceRecorder::new(trace_id, capacity)
            .expect_err("invalid recorder must be rejected");
        assert!(
            error.to_string().contains(expected),
            "unexpected error for trace_id={trace_id:?}, capacity={capacity}: {error}"
        );
    }
}
