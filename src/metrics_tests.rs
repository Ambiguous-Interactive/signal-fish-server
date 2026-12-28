use super::*;
use std::sync::Arc;

#[tokio::test]
async fn metrics_snapshot_preserves_fractional_timestamp_bytes() {
    let mut snapshot = ServerMetrics::new().snapshot().await;
    snapshot.timestamp = "2024-01-02T03:04:05.100Z".parse().unwrap();
    let value = serde_json::to_value(snapshot).unwrap();
    assert_eq!(value["timestamp"], "2024-01-02T03:04:05.100Z");
}

#[test]
fn test_average_matches_full_metrics_for_all_histogram_states() {
    for significant_figures in [1, 2, 3] {
        for samples in [
            vec![0],
            vec![777; 100],
            vec![
                0,
                1,
                999,
                1_000,
                50_000,
                299_999_999,
                300_000_000,
                600_000_000,
            ],
            (0..5000).collect(),
            (0..5000).map(|sample| sample * 100).collect(),
            (0..101)
                .map(|sample| if sample < 99 { 1 } else { 300_000_000 })
                .collect(),
        ] {
            let mut tracker = ResponseTimeTracker::with_bounds(1, 300_000_000, significant_figures);
            assert_eq!(tracker.get_average("missing"), None);
            tracker.operations.insert(
                "empty".to_string(),
                OperationLatencyHistogram::new(1, 300_000_000, significant_figures),
            );
            assert_eq!(tracker.get_average("empty"), None);
            tracker.operations.insert(
                "unavailable".to_string(),
                OperationLatencyHistogram { histogram: None },
            );
            assert_eq!(tracker.get_average("unavailable"), None);
            for sample in samples {
                tracker.add_sample("room_join", Duration::from_micros(sample));
            }
            assert_eq!(
                tracker.get_average("room_join"),
                tracker
                    .get_latency_metrics("room_join")
                    .and_then(|metrics| metrics.average_ms)
            );
        }
    }
}

#[test]
fn response_time_tracker_reuses_operations_and_preserves_sample_bounds() {
    let mut tracker = ResponseTimeTracker::with_bounds(1, 10_000, 3);
    assert!(tracker.get_latency_metrics("missing").is_none());
    for operation in ["websocket_ping_rtt", "", "房间延迟"] {
        // Each lookup uses a distinct owned string with identical contents.
        for (micros, clamped) in [(0, false), (500, false), (10_000, false), (20_000, true)] {
            let name = operation.to_owned();
            assert_eq!(
                tracker.add_sample(&name, Duration::from_micros(micros)),
                clamped,
                "operation={operation:?}, micros={micros}"
            );
        }
        let metrics = tracker
            .get_latency_metrics(operation)
            .expect("known operation");
        assert_eq!(metrics.sample_count, 4);
        assert_eq!(metrics.min_ms, Some(0.0));
        assert!(metrics
            .max_ms
            .is_some_and(|value| (10.0..10.01).contains(&value)));
    }
    assert_eq!(tracker.operations.len(), 3);
}

#[test]
fn operation_latency_range_grows_without_changing_metrics_or_limits() {
    for (lowest, highest, precision) in [(1, 300_000_000, 3), (100, 10_000_000, 2), (1, 2, 1)] {
        let mut actual = OperationLatencyHistogram::new(lowest, highest, precision);
        let mut expected = OperationLatencyHistogram {
            histogram: Some(Histogram::new_with_bounds(lowest, highest, precision).unwrap()),
        };
        let initial_buckets = actual.histogram.as_ref().unwrap().distinct_values();
        let full_buckets = expected.histogram.as_ref().unwrap().distinct_values();
        if highest > 2 {
            assert!(
                initial_buckets < full_buckets,
                "initial={initial_buckets}, full={full_buckets}"
            );
        }
        for sample in [
            0,
            1,
            lowest,
            777,
            65_535,
            1_000_000,
            highest,
            highest.saturating_add(1),
            u64::MAX,
        ] {
            assert_eq!(
                actual.record(sample, highest),
                expected.record(sample, highest)
            );
            assert_eq!(
                serde_json::to_value(actual.metrics()).unwrap(),
                serde_json::to_value(expected.metrics()).unwrap(),
                "lowest={lowest}, highest={highest}, precision={precision}, sample={sample}"
            );
        }
    }
}

#[test]
#[ignore = "isolated operation latency memory profile"]
fn operation_latency_memory_profile() {
    let fixed = std::env::var_os("SIGNAL_FISH_FIXED_LATENCY_RANGE").is_some();
    let mut histograms = Vec::new();
    for _ in 0..128 {
        let mut histogram = if fixed {
            OperationLatencyHistogram {
                histogram: Some(Histogram::new_with_bounds(1, 300_000_000, 3).unwrap()),
            }
        } else {
            OperationLatencyHistogram::new(1, 300_000_000, 3)
        };
        for sample in [0, 100, 500, 1_000, 4_000] {
            histogram.record(sample, 300_000_000);
        }
        histograms.push(histogram);
    }
    let buckets: usize = histograms
        .iter()
        .map(|histogram| histogram.histogram.as_ref().unwrap().distinct_values())
        .sum();
    let checksum: u64 = histograms
        .iter()
        .map(|histogram| histogram.metrics().unwrap().sample_count)
        .sum();
    println!(
        "OPERATION_LATENCY_MEMORY fixed={fixed} histograms={} bucket_bytes={} checksum={checksum}",
        histograms.len(),
        buckets * std::mem::size_of::<u64>()
    );
    std::hint::black_box(histograms);
}

// -----------------------------------------------------------------------
// E. Metrics atomic tests
// -----------------------------------------------------------------------

/// E20: Decrement from 0 stays at 0, not u64::MAX (underflow prevention).
#[tokio::test]
async fn test_decrement_active_connections_no_underflow() {
    let metrics = ServerMetrics::new();

    // Decrement 10 times from 0
    for _ in 0..10 {
        metrics.decrement_active_connections();
    }

    let value = metrics.active_connections.load(Ordering::Relaxed);
    assert_eq!(
        value, 0,
        "active_connections should remain 0 after decrement from 0, got {value}"
    );

    // The production code always increments disconnections even when the
    // active_connections decrement is a no-op, so verify the side-effect.
    assert_eq!(
            metrics.disconnections.load(Ordering::Relaxed),
            10,
            "disconnections should still be incremented 10 times even when active_connections was already 0"
        );
}

/// E21: Decrement reconnection_sessions_active from 0 stays at 0.
#[tokio::test]
async fn test_decrement_reconnection_sessions_no_underflow() {
    let metrics = ServerMetrics::new();

    // Decrement 10 times from 0
    for _ in 0..10 {
        metrics.decrement_reconnection_sessions_active();
    }

    let value = metrics.reconnection_sessions_active.load(Ordering::Relaxed);
    assert_eq!(
        value, 0,
        "reconnection_sessions_active should remain 0 after decrement from 0, got {value}"
    );
}

/// E22: Sequential phases of concurrent operations yield correct count.
///
/// Phase 1: Increment connections 100 times concurrently.
/// Phase 2: (after all increments complete) Decrement 50 times concurrently.
/// Final active_connections should be 50.
///
/// Note: this tests sequential phases of concurrent operations, not
/// simultaneous increments and decrements.
#[tokio::test]
async fn test_concurrent_increment_decrement_active_connections() {
    let metrics = Arc::new(ServerMetrics::new());

    // Miri scales the fan-out down: barrier-synchronized tasks cost minutes
    // under the interpreter; the atomic-conservation claim itself does not
    // depend on the participant count.
    let increments: u64 = if cfg!(miri) { 20 } else { 100 };
    let decrements: u64 = if cfg!(miri) { 10 } else { 50 };

    // Phase 1: concurrent increments
    let inc_barrier = Arc::new(tokio::sync::Barrier::new(
        increments.try_into().expect("fan-out fits usize"),
    ));
    let mut handles = Vec::with_capacity(increments.try_into().expect("fan-out fits usize"));
    for _ in 0..increments {
        let metrics = Arc::clone(&metrics);
        let barrier = Arc::clone(&inc_barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            metrics.increment_connections();
        }));
    }
    for handle in handles {
        handle.await.expect("increment task should not panic");
    }

    let after_inc = metrics.active_connections.load(Ordering::Relaxed);
    assert_eq!(
        after_inc, increments,
        "After all increments, active_connections should match them, got {after_inc}"
    );

    // Phase 2: concurrent decrements
    let dec_barrier = Arc::new(tokio::sync::Barrier::new(
        decrements.try_into().expect("fan-out fits usize"),
    ));
    let mut handles = Vec::with_capacity(decrements.try_into().expect("fan-out fits usize"));
    for _ in 0..decrements {
        let metrics = Arc::clone(&metrics);
        let barrier = Arc::clone(&dec_barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            metrics.decrement_active_connections();
        }));
    }
    for handle in handles {
        handle.await.expect("decrement task should not panic");
    }

    let final_value = metrics.active_connections.load(Ordering::Relaxed);
    assert_eq!(
        final_value,
        increments - decrements,
        "after all increments and decrements, active_connections should be their \
             difference, got {final_value}"
    );

    // total_connections is monotonic (only incremented, never decremented)
    let total = metrics.total_connections.load(Ordering::Relaxed);
    assert_eq!(
        total, increments,
        "total_connections should equal the increment count (never decremented), got {total}"
    );
}

/// The per-app relay byte attribution and per-sender eviction
/// attribution maps (#530) behave as cumulative counters: attribution
/// accumulates, the eviction ledger follows a reconnection identity
/// swap, and unregistering the sender drops its series.
#[test]
fn attribution_ledgers_accumulate_rekey_and_unregister() {
    let metrics = ServerMetrics::new();
    let app_id = uuid::Uuid::new_v4();
    metrics.record_app_relay_bytes(&app_id, 300);
    metrics.record_app_relay_bytes(&app_id, 200);
    assert_eq!(
        metrics.app_relay_bytes_snapshot().get(&app_id),
        Some(&500),
        "attribution accumulates admitted bytes"
    );

    let sender = crate::protocol::PlayerId::new_v4();
    let reassigned = crate::protocol::PlayerId::new_v4();
    // The ledger's lifetime is the connection registration's.
    metrics.register_slow_consumer_eviction_attributions(sender);
    metrics.record_slow_consumer_eviction(&sender);
    metrics.record_slow_consumer_eviction(&sender);
    metrics.rekey_slow_consumer_eviction_attributions(&sender, reassigned);
    assert_eq!(
        metrics
            .slow_consumer_eviction_attributions_snapshot()
            .get(&reassigned),
        Some(&2),
        "the attribution ledger follows the surviving connection identity"
    );
    metrics.unregister_slow_consumer_eviction_attributions(&reassigned);
    assert!(
        metrics
            .slow_consumer_eviction_attributions_snapshot()
            .is_empty(),
        "a disconnected sender's series disappears, keeping the map bounded"
    );
    metrics.record_slow_consumer_eviction(&reassigned);
    assert!(
        metrics
            .slow_consumer_eviction_attributions_snapshot()
            .is_empty(),
        "a departed sender can never resurrect its series: the record is a \
             no-op once the ledger is gone"
    );
    let live_sender = crate::protocol::PlayerId::new_v4();
    metrics.register_slow_consumer_eviction_attributions(live_sender);
    assert!(
        metrics
            .slow_consumer_eviction_attributions_snapshot()
            .is_empty(),
        "a live sender without evictions stays out of the snapshot: the zero \
             ledger exists for lifetime bounding, not observability"
    );
}

#[tokio::test]
async fn rate_limit_aggregate_is_conserved_during_concurrent_updates() {
    let metrics = Arc::new(ServerMetrics::new());
    // Miri scales the loop counts down: the conservation claim is checked
    // at every snapshot, so fewer interleavings still cover it without
    // minutes of interpretation.
    let writes = if cfg!(miri) { 1_000 } else { 10_000 };
    let snapshots = if cfg!(miri) { 100 } else { 1_000 };
    let writer_metrics = Arc::clone(&metrics);
    let writer = tokio::spawn(async move {
        let kinds = [
            RateLimitRejection::Auth,
            RateLimitRejection::RoomCreation,
            RateLimitRejection::JoinAttempt,
            RateLimitRejection::Signal,
            RateLimitRejection::SignalError,
            RateLimitRejection::RelayBandwidth,
            RateLimitRejection::RelayRoomBandwidth,
        ];
        for index in 0..writes {
            writer_metrics.record_rate_limit_rejection(kinds[index % kinds.len()]);
            if index.is_multiple_of(32) {
                tokio::task::yield_now().await;
            }
        }
    });

    for _ in 0..snapshots {
        let rate_limits = metrics.snapshot().await.rate_limiting;
        assert_eq!(
            rate_limits.rate_limit_rejections,
            rate_limits.auth_rejections
                + rate_limits.room_creation_rejections
                + rate_limits.join_attempt_rejections
                + rate_limits.signal_rejections
                + rate_limits.signal_error_rejections
                + rate_limits.relay_bandwidth_rejections
                + rate_limits.relay_room_bandwidth_rejections
        );
        tokio::task::yield_now().await;
    }
    writer.await.expect("writer task must not panic");
}

#[tokio::test]
async fn rate_limit_aggregate_is_derived_from_category_samples() {
    let metrics = ServerMetrics::new();
    metrics
        .rate_limit_auth_rejections
        .store(2, Ordering::Relaxed);
    metrics
        .rate_limit_signal_rejections
        .store(3, Ordering::Relaxed);

    let rate_limits = metrics.snapshot().await.rate_limiting;
    assert_eq!(rate_limits.rate_limit_rejections, 5);
    assert_eq!(
        rate_limits.rate_limit_rejections,
        rate_limits.auth_rejections
            + rate_limits.room_creation_rejections
            + rate_limits.join_attempt_rejections
            + rate_limits.signal_rejections
            + rate_limits.signal_error_rejections
            + rate_limits.relay_bandwidth_rejections
            + rate_limits.relay_room_bandwidth_rejections
    );
}

/// The egress counter is the scrape-side twin of the relay admission
/// counter: recordings accumulate additively into the connection
/// snapshot exactly as sent bytes land.
#[tokio::test]
async fn websocket_egress_bytes_accumulate_into_the_connection_snapshot() {
    let metrics = ServerMetrics::new();
    assert_eq!(
        metrics.snapshot().await.connections.websocket_egress_bytes,
        0
    );
    metrics.record_websocket_egress_bytes(96);
    metrics.record_websocket_egress_bytes(1024);
    assert_eq!(
        metrics.snapshot().await.connections.websocket_egress_bytes,
        1120
    );
}

#[tokio::test]
async fn websocket_upgrade_attempts_are_conserved_across_every_outcome() {
    let metrics = ServerMetrics::new();
    for (outcome, count) in [
        (WebSocketUpgradeOutcome::Accepted, 1),
        (WebSocketUpgradeOutcome::RejectedOrigin, 2),
        (WebSocketUpgradeOutcome::RejectedDraining, 3),
        (WebSocketUpgradeOutcome::RejectedTokenBindingOffer, 4),
        (WebSocketUpgradeOutcome::RejectedTokenBindingNegotiation, 5),
        (WebSocketUpgradeOutcome::RejectedServerFault, 6),
    ] {
        for _ in 0..count {
            metrics.increment_websocket_upgrade_attempts();
            metrics.record_websocket_upgrade_outcome(outcome);
        }
    }

    let upgrades = metrics.snapshot().await.connections.websocket_upgrades;
    assert_eq!(
        upgrades,
        WebSocketUpgradeMetrics {
            attempts: 21,
            accepted: 1,
            rejected_origin: 2,
            rejected_draining: 3,
            rejected_token_binding_offer: 4,
            rejected_token_binding_negotiation: 5,
            rejected_server_fault: 6,
            failed_after_accept: 0,
        }
    );
    assert_eq!(
        upgrades.attempts,
        upgrades.accepted
            + upgrades.rejected_origin
            + upgrades.rejected_draining
            + upgrades.rejected_token_binding_offer
            + upgrades.rejected_token_binding_negotiation
            + upgrades.rejected_server_fault
    );
}

/// A failed socket handover after a 101 is reported beside the outcome
/// lanes but excluded from the attempts conservation sum: the upgrade was
/// accepted, yet no socket existed to account a connection for.
#[tokio::test]
async fn failed_after_accept_is_tracked_outside_the_outcome_conservation_sum() {
    let metrics = ServerMetrics::new();
    metrics.increment_websocket_upgrade_attempts();
    metrics.record_websocket_upgrade_outcome(WebSocketUpgradeOutcome::Accepted);
    metrics.increment_websocket_upgrades_failed_after_accept();

    let upgrades = metrics.snapshot().await.connections.websocket_upgrades;
    assert_eq!(upgrades.attempts, 1);
    assert_eq!(upgrades.accepted, 1);
    assert_eq!(upgrades.failed_after_accept, 1);
    assert_eq!(upgrades.attempts, upgrades.accepted);
}

/// #1928: each live write of queued items lands in one bucket by the
/// frames it flushed. Buckets are cumulative, a count above the largest
/// bound reaches only the total, and `frames` sums every write.
#[tokio::test]
async fn flush_frames_histogram_counts_live_writes_by_frames() {
    let metrics = ServerMetrics::new();
    for frames in [1, 1, 3, 16, 17] {
        metrics.record_websocket_flush_frames(frames);
    }

    let flushes = metrics.snapshot().await.connections.websocket_flush_frames;

    assert_eq!(flushes.cumulative_buckets, [2, 2, 3, 3, 4]);
    assert_eq!(flushes.count, 5);
    assert_eq!(flushes.frames, 38);
}

/// Retry-success rates must read `null` (never a fabricated `1.0`) while
/// zero attempts exist, so alert thresholds like `< 0.9` cannot see a
/// healthy 100% for a server that has never retried. The first recorded
/// attempt makes the rate defined and honest.
#[tokio::test]
async fn retry_success_rates_are_null_until_an_attempt_exists() {
    let metrics = ServerMetrics::new();
    let race = metrics.snapshot().await.race_conditions;
    assert_eq!(
        race.retry_success_rate, None,
        "an idle server must not advertise a 100% generic-retry success rate"
    );
    assert_eq!(
        race.room_code_retry_success_rate, None,
        "an idle server must not advertise a 100% room-code retry success rate"
    );

    // One failed attempt defines the rate at its real (failing) value.
    metrics.increment_retry_attempts();
    let race = metrics.snapshot().await.race_conditions;
    assert_eq!(race.retry_attempts, 1);
    assert_eq!(race.retry_success_rate, Some(0.0));
}
