use super::*;
use crate::metrics::{RateLimitRejection, ServerMetrics};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;

/// Test render over an empty queue sample and an empty live-state
/// sample: most tests assert snapshot counters, not the scrape-time
/// gauges. Those have their own dedicated tests below.
fn render(snapshot: &MetricsSnapshot) -> String {
    render_prometheus_metrics(
        snapshot,
        &OutboundQueueSample::default(),
        &LiveStateSample::default(),
        &SocketIoSample::default(),
        tokio::time::Instant::now(),
    )
}

fn render_with_queue_at(
    snapshot: &MetricsSnapshot,
    queue_sample: &OutboundQueueSample,
    now: tokio::time::Instant,
) -> String {
    render_prometheus_metrics(
        snapshot,
        queue_sample,
        &LiveStateSample::default(),
        &SocketIoSample::default(),
        now,
    )
}

fn rendered_u64(rendered: &str, name: &str) -> u64 {
    rendered
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name} ")))
        .expect("rendered metric must exist")
        .parse()
        .expect("rendered metric must be an exact u64")
}

/// #1928: frames per live flush is a standard Prometheus histogram with
/// cumulative `le` buckets, `+Inf`, `_sum` and `_count`.
#[tokio::test]
async fn flush_frames_render_as_a_histogram() {
    let metrics = ServerMetrics::new();
    for frames in [1, 3, 8] {
        metrics.record_websocket_flush_frames(frames);
    }

    let rendered = render(&metrics.snapshot().await);

    for line in [
        "# TYPE signal_fish_websocket_flush_frames histogram",
        "signal_fish_websocket_flush_frames_bucket{le=\"1\"} 1",
        "signal_fish_websocket_flush_frames_bucket{le=\"2\"} 1",
        "signal_fish_websocket_flush_frames_bucket{le=\"4\"} 2",
        "signal_fish_websocket_flush_frames_bucket{le=\"8\"} 3",
        "signal_fish_websocket_flush_frames_bucket{le=\"16\"} 3",
        "signal_fish_websocket_flush_frames_bucket{le=\"+Inf\"} 3",
        "signal_fish_websocket_flush_frames_sum 12",
        "signal_fish_websocket_flush_frames_count 3",
    ] {
        assert!(
            rendered.lines().any(|rendered_line| rendered_line == line),
            "missing {line:?}"
        );
    }
}

/// #1928: the largest bucket is the coalesced-write cap, so every write
/// the writer makes lands in a bounded bucket.
#[test]
fn flush_frame_buckets_end_at_the_coalesced_frame_cap() {
    assert_eq!(
        crate::metrics::FLUSH_FRAME_BUCKETS.last().copied(),
        u64::try_from(crate::websocket::sending::MAX_COALESCED_FRAMES).ok()
    );
}

/// The HELP lines are the operator-facing contract for alerting on these
/// counters. Pin them exactly: the backpressure counter must not claim the
/// parked message was still delivered (a parked wait can also resolve as a
/// channel-closed, fail-closed, or cancelled loss), and the drop counter
/// must enumerate every cause, including cancelled backpressured waits.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn delivery_loss_help_lines_match_their_accounted_semantics() {
    let rendered = render(&ServerMetrics::new().snapshot().await);
    for (name, help) in [
        (
            "signal_fish_websocket_messages_dropped_total",
            "Server messages that could not be delivered: abandoned together with a slow-consumer or already-closing connection, abandoned when their backpressured delivery wait was cancelled (for example by shutdown drain; the recipient is not at fault), or replaced by an error frame because a binary payload could not be converted for the recipient",
        ),
        (
            "signal_fish_websocket_backpressure_events_total",
            "Times a full outbound queue forced delivery to wait for capacity; the wait may still end in delivery or in a loss accounted by signal_fish_websocket_messages_dropped_total or signal_fish_websocket_deliveries_channel_closed_total",
        ),
    ] {
        let expected_line = format!("# HELP {name} {help}");
        assert!(
            rendered.contains(&expected_line),
            "HELP contract drifted for {name}:\nexpected: {expected_line}"
        );
    }
    assert!(
        !rendered.contains("message still delivered"),
        "the backpressure HELP must not promise delivery: parked waits can resolve as accounted losses"
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn prometheus_metrics_survive_promtool_check() {
    let promtool_path = match std::env::var_os("PROMTOOL") {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        _ => {
            eprintln!("PROMTOOL environment variable not set; skipping promtool validation test.");
            return;
        }
    };

    let metrics = ServerMetrics::new();
    let snapshot = metrics.snapshot().await;
    let rendered = render(&snapshot);

    let mut child = Command::new(promtool_path)
        .arg("check")
        .arg("metrics")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start promtool");

    {
        let stdin = child.stdin.as_mut().expect("stdin missing for promtool");
        stdin
            .write_all(rendered.as_bytes())
            .expect("failed to write metrics payload to promtool stdin");
    }

    let output = child
        .wait_with_output()
        .expect("failed to wait for promtool result");

    assert!(
        output.status.success(),
        "promtool reported an invalid metrics payload\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn dashboard_cache_age_gauge_appears_only_after_a_successful_refresh() {
    let metrics = ServerMetrics::new();
    metrics.increment_dashboard_cache_refresh_failures();
    metrics.increment_dashboard_cache_refresh_failures();

    let failing = render(&metrics.snapshot().await);
    assert!(
        !failing.contains("signal_fish_dashboard_cache_age_seconds"),
        "persistent refresh failures must not render a fresh-looking age of 0"
    );
    assert!(failing.contains("signal_fish_dashboard_cache_refresh_failures_total 2"));

    metrics.set_dashboard_cache_last_refresh(jiff::Timestamp::now());
    let refreshed = render(&metrics.snapshot().await);
    assert!(
        refreshed.contains("signal_fish_dashboard_cache_age_seconds"),
        "a successful refresh must publish the age gauge"
    );
    assert!(refreshed.contains("signal_fish_dashboard_cache_refreshes_total 1"));
}

/// The egress counter renders beside its sender-side twin with the exact
/// recorded value: the capacity runner's amplification pair is read from
/// this exposition.
#[tokio::test]
async fn egress_bytes_render_beside_their_relay_ingress_twin() {
    let metrics = ServerMetrics::new();
    metrics.record_relay_bytes(96);
    metrics.record_websocket_egress_bytes(192);

    let rendered = render(&metrics.snapshot().await);
    assert!(
        rendered.contains("signal_fish_relay_bytes_total 96"),
        "ingress twin line: {rendered}"
    );
    assert!(
        rendered.contains("signal_fish_websocket_egress_bytes_total 192"),
        "egress line: {rendered}"
    );
    assert!(
        rendered.contains("# TYPE signal_fish_websocket_egress_bytes_total counter"),
        "egress must be a counter: {rendered}"
    );
}

/// The socket counters render as counters with the exact sampled values.
/// The capacity runner divides them by receipts (issue #1923).
#[tokio::test]
async fn socket_io_counters_render_exact_values() {
    let rendered = render_prometheus_metrics(
        &ServerMetrics::new().snapshot().await,
        &OutboundQueueSample::default(),
        &LiveStateSample::default(),
        &SocketIoSample {
            writes: 7,
            write_bytes: 700,
            reads: 3,
            read_bytes: 90,
        },
        tokio::time::Instant::now(),
    );
    for (name, value) in [
        ("signal_fish_socket_writes_total", 7),
        ("signal_fish_socket_write_bytes_total", 700),
        ("signal_fish_socket_reads_total", 3),
        ("signal_fish_socket_read_bytes_total", 90),
    ] {
        assert_eq!(rendered_u64(&rendered, name), value, "{name}");
        assert!(
            rendered.contains(&format!("# TYPE {name} counter")),
            "{name} must be a counter: {rendered}"
        );
    }
}

/// The queue gauges are the scrape-time posture exactly: an empty sample
/// renders zeros (a gauge must exist so a scrape gap is distinguishable
/// from a missing series), and a populated sample renders its depth plus
/// an age measured against the passed scrape instant.
#[tokio::test]
async fn queue_gauges_render_scrape_time_depth_and_age() {
    let empty = render(&ServerMetrics::new().snapshot().await);
    assert!(
        empty.contains("signal_fish_websocket_queue_depth 0"),
        "empty queue depth renders zero: {empty}"
    );
    assert!(
        empty.contains("signal_fish_websocket_queue_oldest_age_milliseconds 0"),
        "empty queue age renders zero: {empty}"
    );
    assert!(
        empty.contains("# TYPE signal_fish_websocket_queue_depth gauge")
            && empty.contains("# TYPE signal_fish_websocket_queue_oldest_age_milliseconds gauge"),
        "both queue series must be gauges: {empty}"
    );

    let now = tokio::time::Instant::now();
    let sample = OutboundQueueSample {
        total_depth: 7,
        oldest_enqueued_at: Some(now - std::time::Duration::from_millis(250)),
    };
    let populated = render_with_queue_at(&ServerMetrics::new().snapshot().await, &sample, now);
    assert!(
        populated.contains("signal_fish_websocket_queue_depth 7"),
        "depth line: {populated}"
    );
    let age = rendered_u64(
        &populated,
        "signal_fish_websocket_queue_oldest_age_milliseconds",
    );
    assert_eq!(
        age, 250,
        "age is the sample's enqueue-to-scrape span, measured against the passed instant"
    );
}

/// The live-state gauges are scrape-time counts: a populated sample
/// renders exact values as gauges, and an unavailable field renders NO
/// series at all (an absence must stay distinguishable from a
/// fabricated zero — the opposite contract of the queue gauges, which
/// the spawned binary can always answer).
#[tokio::test]
async fn live_state_gauges_render_sampled_values_and_stay_absent_when_unavailable() {
    let empty_live = render(&ServerMetrics::new().snapshot().await);
    assert!(
        !empty_live.contains("signal_fish_rooms_live"),
        "an unavailable live-room count must not fabricate a series: {empty_live}"
    );
    assert!(
        !empty_live.contains("signal_fish_reconnection_pending"),
        "an unavailable pending-reconnection count must not fabricate a series"
    );

    let populated_live = LiveStateSample {
        rooms: Some(3),
        occupants: Some(9),
        pending_publications: Some(1),
        pending_reconnections: Some(2),
        replay_rooms: Some(1),
        replay_events: Some(12),
    };
    let rendered = render_prometheus_metrics(
        &ServerMetrics::new().snapshot().await,
        &OutboundQueueSample::default(),
        &populated_live,
        &SocketIoSample::default(),
        tokio::time::Instant::now(),
    );
    for (name, value) in [
        ("signal_fish_rooms_live", 3),
        ("signal_fish_room_occupants_live", 9),
        ("signal_fish_cleanup_pending_publications", 1),
        ("signal_fish_reconnection_pending", 2),
        ("signal_fish_replay_rooms_retained", 1),
        ("signal_fish_replay_events_retained", 12),
    ] {
        assert!(
            rendered.contains(&format!("{name} {value}")),
            "{name} must render its sampled value {value}: {rendered}"
        );
        assert!(
            rendered.contains(&format!("# TYPE {name} gauge")),
            "{name} must be a gauge: {rendered}"
        );
    }
}

/// The maintenance sweep pair is snapshot-carried: the sweep counter is
/// a counter, the last duration a gauge.
#[tokio::test]
async fn maintenance_sweep_series_render_from_the_snapshot() {
    let metrics = ServerMetrics::new();
    metrics.record_maintenance_sweep(std::time::Duration::from_millis(42));
    metrics.record_maintenance_sweep(std::time::Duration::from_millis(5));
    let rendered = render(&metrics.snapshot().await);
    assert!(
        rendered.contains("signal_fish_maintenance_sweeps_total 2"),
        "sweep counter renders its count: {rendered}"
    );
    assert!(
        rendered.contains("# TYPE signal_fish_maintenance_sweeps_total counter"),
        "sweep count must be a counter: {rendered}"
    );
    assert_eq!(
        rendered_u64(
            &rendered,
            "signal_fish_maintenance_last_duration_milliseconds"
        ),
        5,
        "the duration gauge carries the MOST RECENT completed sweep, not the total"
    );
    assert!(
        rendered.contains("# TYPE signal_fish_maintenance_last_duration_milliseconds gauge"),
        "duration must be a gauge: {rendered}"
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn test_render_prometheus_metrics_includes_core_counters() {
    let metrics = ServerMetrics::new();
    metrics.increment_connections();
    metrics.increment_connections();
    metrics.decrement_active_connections();
    metrics.record_rate_limit_rejection(RateLimitRejection::Auth);

    let snapshot = metrics.snapshot().await;
    let rendered = render(&snapshot);

    assert!(
        rendered.contains("signal_fish_connections_total 2"),
        "expected connections counter line"
    );
    assert!(
        rendered.contains("signal_fish_rate_limit_auth_rejections_total 1"),
        "expected auth rate limit rejection counter"
    );
    assert!(
        rendered.contains("signal_fish_rate_limit_rejections_total 1"),
        "expected rate limit rejection counter"
    );
    assert!(
        !rendered.contains("signal_fish_queries_total"),
        "unwired query counters must not be exported"
    );
    assert!(
        rendered.contains("signal_fish_websocket_messages_dropped_total 0"),
        "expected websocket drop counter line"
    );
    assert!(
        rendered.contains("signal_fish_websocket_upgrade_attempts_total 0"),
        "expected websocket upgrade-attempt counter line"
    );
    for outcome in [
        "accepted",
        "rejected_origin",
        "rejected_draining",
        "rejected_token_binding_offer",
        "rejected_token_binding_negotiation",
        "rejected_server_fault",
    ] {
        assert!(
            rendered.contains(&format!(
                "signal_fish_websocket_upgrade_outcomes_total{{outcome=\"{outcome}\"}} 0"
            )),
            "expected zero websocket upgrade outcome for {outcome}"
        );
    }
    assert!(
        rendered.contains("signal_fish_websocket_upgrades_failed_after_accept_total 0"),
        "expected zero failed-after-accept upgrade counter line"
    );

    metrics
        .total_connections
        .store((1_u64 << 53) + 1, Ordering::Relaxed);
    metrics.disconnections.store(u64::MAX, Ordering::Relaxed);
    let exact_integer_rendering = render(&metrics.snapshot().await);
    assert_eq!(
        rendered_u64(&exact_integer_rendering, "signal_fish_connections_total"),
        (1_u64 << 53) + 1
    );
    assert_eq!(
        rendered_u64(
            &exact_integer_rendering,
            "signal_fish_connections_disconnections_total"
        ),
        u64::MAX
    );
    assert!(
        rendered.contains("signal_fish_websocket_ping_timeouts_total 0"),
        "expected websocket ping timeout counter line"
    );
    assert!(
        rendered.contains("signal_fish_websocket_ping_probes_skipped_activity_total 0"),
        "expected activity-skipped websocket ping counter line"
    );
    assert!(
        rendered.contains("signal_fish_websocket_ping_probes_cancelled_activity_total 0"),
        "expected activity-cancelled websocket ping counter line"
    );
    assert!(
        rendered.contains("signal_fish_websocket_shutdown_disconnects_total 0"),
        "expected shutdown-drain close counter line"
    );
    assert!(
        rendered.contains("signal_fish_websocket_zero_frame_timeout_disconnects_total 0"),
        "expected zero-frame deadline-cut counter line"
    );
    assert!(
        rendered.contains("signal_fish_websocket_ping_rtt_samples_total 0"),
        "expected websocket ping RTT histogram sample line"
    );
    assert!(
        !rendered.contains("signal_fish_dashboard_cache_age_seconds"),
        "dashboard cache age must not claim 0 (fresh) before the first successful refresh"
    );
    assert!(
        rendered.contains("signal_fish_dashboard_cache_refreshes_total 0"),
        "expected dashboard cache success counter"
    );
    assert!(
        rendered.contains("signal_fish_dashboard_cache_refresh_failures_total 0"),
        "expected dashboard cache failure counter"
    );
    for unwired in [
        "signal_fish_room_creation_latency",
        "signal_fish_room_join_latency",
        "signal_fish_query_latency",
        "signal_fish_errors_total",
        "signal_fish_errors_internal_total",
        "signal_fish_errors_websocket_total",
        "signal_fish_errors_validation_total",
    ] {
        assert!(
            !rendered.contains(unwired),
            "unwired series {unwired} must not be exported"
        );
    }
}

/// The per-app relay byte attribution and the per-sender slow-consumer
/// eviction attribution (issue #530) export as labeled counter series.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn test_render_prometheus_metrics_includes_labeled_attribution_series() {
    let metrics = ServerMetrics::new();
    let app_a = uuid::Uuid::new_v4();
    let app_b = uuid::Uuid::new_v4();
    let sender_a = crate::protocol::PlayerId::new_v4();
    let sender_b = crate::protocol::PlayerId::new_v4();
    metrics.record_app_relay_bytes(&app_a, 300);
    metrics.record_app_relay_bytes(&app_a, 200);
    metrics.record_app_relay_bytes(&app_b, 1000);
    metrics.register_slow_consumer_eviction_attributions(sender_a);
    metrics.register_slow_consumer_eviction_attributions(sender_b);
    metrics.record_slow_consumer_eviction(&sender_a);
    metrics.record_slow_consumer_eviction(&sender_a);
    metrics.record_slow_consumer_eviction(&sender_b);

    let rendered = render(&metrics.snapshot().await);

    let app_lines: Vec<&str> = rendered
        .lines()
        .filter(|line| line.starts_with("signal_fish_relay_app_bytes_total{"))
        .collect();
    assert_eq!(
        app_lines.len(),
        2,
        "one series per attributed application: {app_lines:?}"
    );
    assert!(app_lines.iter().any(
        |line| *line == format!("signal_fish_relay_app_bytes_total{{app_id=\"{app_a}\"}} 500")
    ));
    assert!(app_lines.iter().any(
        |line| *line == format!("signal_fish_relay_app_bytes_total{{app_id=\"{app_b}\"}} 1000")
    ));
    assert!(rendered.contains("# TYPE signal_fish_relay_app_bytes_total counter"));

    let eviction_lines: Vec<&str> = rendered
        .lines()
        .filter(|line| {
            line.starts_with("signal_fish_websocket_slow_consumer_eviction_attributions_total{")
        })
        .collect();
    assert_eq!(
        eviction_lines.len(),
        2,
        "one series per attributed sender: {eviction_lines:?}"
    );
    assert!(eviction_lines.iter().any(|line| *line
        == format!("signal_fish_websocket_slow_consumer_eviction_attributions_total{{sender=\"{sender_a}\"}} 2")));
    assert!(eviction_lines.iter().any(|line| *line
        == format!("signal_fish_websocket_slow_consumer_eviction_attributions_total{{sender=\"{sender_b}\"}} 1")));
}

/// #2057: each codec counter renders one labeled series per label value,
/// and each increment lands on its own series.
#[tokio::test]
async fn test_render_prometheus_metrics_includes_game_data_codec_counters() {
    use crate::metrics::{CodecResyncOutcome, CodecWithholdReason};
    use crate::protocol::compact::GameDataCodec;

    let metrics = ServerMetrics::new();
    metrics.increment_codec_frames_relayed(GameDataCodec::Zstd);
    for _ in 0..2 {
        metrics.increment_codec_frames_relayed(GameDataCodec::ZstdStream);
    }
    metrics.increment_codec_frames_withheld(CodecWithholdReason::Codec);
    for _ in 0..2 {
        metrics.increment_codec_frames_withheld(CodecWithholdReason::Format);
    }
    for _ in 0..3 {
        metrics.increment_codec_frames_withheld(CodecWithholdReason::Barrier);
    }
    metrics.increment_codec_resync_requests(CodecResyncOutcome::Relayed);
    for _ in 0..2 {
        metrics.increment_codec_resync_requests(CodecResyncOutcome::RateLimited);
    }
    for _ in 0..3 {
        metrics.increment_codec_resync_requests(CodecResyncOutcome::Dropped);
    }

    let snapshot = metrics.snapshot().await;
    let codecs = snapshot.connections.game_data_codecs;
    assert_eq!(
        codecs,
        crate::metrics::GameDataCodecMetrics {
            frames_relayed_zstd: 1,
            frames_relayed_zstd_stream: 2,
            frames_withheld_codec: 1,
            frames_withheld_format: 2,
            frames_withheld_barrier: 3,
            resync_relayed: 1,
            resync_rate_limited: 2,
            resync_dropped: 3,
        }
    );
    let rendered = render(&snapshot);
    for line in [
        "signal_fish_game_data_codec_frames_relayed_total{codec=\"zstd\"} 1",
        "signal_fish_game_data_codec_frames_relayed_total{codec=\"zstd_stream\"} 2",
        "signal_fish_game_data_codec_frames_withheld_total{reason=\"codec\"} 1",
        "signal_fish_game_data_codec_frames_withheld_total{reason=\"format\"} 2",
        "signal_fish_game_data_codec_frames_withheld_total{reason=\"barrier\"} 3",
        "signal_fish_game_data_codec_resync_requests_total{outcome=\"relayed\"} 1",
        "signal_fish_game_data_codec_resync_requests_total{outcome=\"rate_limited\"} 2",
        "signal_fish_game_data_codec_resync_requests_total{outcome=\"dropped\"} 3",
        "# TYPE signal_fish_game_data_codec_frames_relayed_total counter",
        "# TYPE signal_fish_game_data_codec_frames_withheld_total counter",
        "# TYPE signal_fish_game_data_codec_resync_requests_total counter",
    ] {
        assert!(
            rendered.lines().any(|rendered_line| rendered_line == line),
            "missing {line}"
        );
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn test_render_prometheus_metrics_pins_distributed_lock_shape() {
    let metrics = ServerMetrics::new();
    let snapshot = metrics.snapshot().await;
    let rendered = render(&snapshot);

    for (name, help) in [
        (
            "signal_fish_distributed_lock_release_failures_total",
            "Total distributed-lock releases that failed because the handle was stale or the release errored",
        ),
        (
            "signal_fish_distributed_lock_cleanup_runs_total",
            "Total successful cleanup executions for distributed locks",
        ),
        (
            "signal_fish_distributed_lock_cleanup_removed_total",
            "Total expired distributed locks removed via cleanup",
        ),
    ] {
        assert!(
            rendered.contains(&format!("# HELP {name} {help}")),
            "wired distributed-lock series {name} must be exported with its exact HELP text"
        );
        assert!(
            rendered.contains(&format!("{name} 0")),
            "wired distributed-lock series {name} must be exported as a counter line"
        );
    }

    // Removed with the #434 wire-or-remove decisions: extend failures had
    // no production extend path, relay client IDs have no relay server, and
    // no membership cache exists in the shipped in-memory backend.
    for unwired in [
        "signal_fish_distributed_lock_extend_failures_total",
        "signal_fish_relay_client_id_reuse_total",
        "signal_fish_relay_client_id_exhaustion_total",
        "signal_fish_cross_instance_membership_cache_hits_total",
        "signal_fish_cross_instance_membership_cache_misses_total",
    ] {
        assert!(
            !rendered.contains(unwired),
            "unwired series {unwired} must not be exported"
        );
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn test_render_prometheus_metrics_includes_delivery_conservation_counters() {
    let metrics = ServerMetrics::new();
    // Drive each conservation counter to a distinct, non-default value so
    // the rendered lines are unambiguous, shaped like a real trace: six
    // attempts resolving as three enqueued, one channel-closed, one
    // canceled, and one slow-consumer drop.
    for _ in 0..6 {
        metrics.increment_websocket_delivery_attempts();
    }
    for _ in 0..3 {
        metrics.increment_websocket_deliveries_enqueued();
    }
    metrics.increment_websocket_deliveries_channel_closed();
    metrics.increment_websocket_deliveries_canceled();
    metrics.increment_websocket_messages_dropped();

    use crate::protocol::DeliveryClass;
    metrics.increment_delivery_class_attempted(DeliveryClass::Reliable);
    metrics.increment_delivery_class_unsupported_format(DeliveryClass::Reliable);
    for _ in 0..2 {
        metrics.increment_delivery_class_attempted(DeliveryClass::Latest);
    }
    metrics.increment_delivery_class_delivered(DeliveryClass::Latest);
    metrics.increment_delivery_class_superseded();
    metrics.increment_delivery_class_attempted(DeliveryClass::Volatile);
    metrics.increment_delivery_class_dropped(DeliveryClass::Volatile);

    let snapshot = metrics.snapshot().await;
    let rendered = render(&snapshot);

    // Exact HELP assertions keep operator semantics from drifting: these
    // four counters (plus the drop counter) carry the delivery
    // conservation law, so their meanings must stay precise.
    let expectations = [
        (
            "signal_fish_websocket_delivery_attempts_total",
            "Delivery attempts routed through reliable server delivery paths (one per message per recipient)",
            6u64,
        ),
        (
            "signal_fish_websocket_deliveries_enqueued_total",
            "Delivery attempts enqueued on the recipient's outbound queue (fast path or after backpressure)",
            3,
        ),
        (
            "signal_fish_websocket_deliveries_channel_closed_total",
            "Delivery attempts that found the recipient's connection already closing (a normal disconnect race, not a delivery fault)",
            1,
        ),
        (
            "signal_fish_websocket_deliveries_canceled_total",
            "Conditional delivery attempts canceled before enqueue because the commit condition no longer held: shutdown drain, caller predicate, or recipient snapshot (not a delivery fault)",
            1,
        ),
    ];

    for (name, help, value) in expectations {
        assert!(
            rendered.contains(&format!("# HELP {name} {help}")),
            "missing exact HELP line for {name}"
        );
        assert!(
            rendered.contains(&format!("# TYPE {name} counter")),
            "missing TYPE counter line for {name}"
        );
        assert!(
            rendered.contains(&format!("{name} {value}")),
            "missing value line `{name} {value}`"
        );
    }

    for (class, outcome, value) in [
        ("reliable", "attempted", 1),
        ("reliable", "unsupported_format", 1),
        ("latest", "attempted", 2),
        ("latest", "delivered", 1),
        ("latest", "superseded", 1),
        ("volatile", "attempted", 1),
        ("volatile", "dropped", 1),
    ] {
        let sample = format!(
            "signal_fish_websocket_delivery_class_outcomes_total{{class=\"{class}\",outcome=\"{outcome}\"}} {value}"
        );
        assert!(rendered.contains(&sample), "missing sample `{sample}`");
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn test_render_prometheus_metrics_includes_reconnection_replay_counters() {
    let metrics = ServerMetrics::new();
    // Drive the replay-ring counters to distinct, non-default values shaped
    // like a real trace: five control events buffered while reconnections
    // were pending, two of which the ring later evicted.
    for _ in 0..5 {
        metrics.add_reconnection_events_buffered(1);
    }
    metrics.add_reconnection_events_evicted(2);

    let snapshot = metrics.snapshot().await;
    let rendered = render(&snapshot);

    // Exact HELP assertions keep operator semantics from drifting: the
    // eviction counter is the capacity alarm for `event_buffer_size`, so
    // its meaning must stay precise.
    let expectations = [
        (
            "signal_fish_reconnection_events_buffered_total",
            "Total lobby events buffered for reconnecting players",
            5u64,
        ),
        (
            "signal_fish_reconnection_events_evicted_total",
            "Control events evicted from a replay ring while a reconnection was pending (that player's missed_events arrives truncated)",
            2,
        ),
    ];

    for (name, help, value) in expectations {
        assert!(
            rendered.contains(&format!("# HELP {name} {help}")),
            "missing exact HELP line for {name}"
        );
        assert!(
            rendered.contains(&format!("# TYPE {name} counter")),
            "missing TYPE counter line for {name}"
        );
        assert!(
            rendered.contains(&format!("{name} {value}")),
            "missing value line `{name} {value}`"
        );
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn test_render_prometheus_metrics_includes_transport_counters() {
    use crate::protocol::{Topology, Transport};

    let metrics = ServerMetrics::new();
    // Drive every P5 transport counter to a distinct, non-default value so the
    // rendered lines are unambiguous.
    metrics.record_topology_selected(Topology::Mesh);
    metrics.record_transport_selected(Transport::WebRtc);
    metrics.increment_session_plans_emitted();
    metrics.increment_session_replans_emitted();
    metrics.increment_session_replans_emitted();
    metrics.increment_session_plans_late_join();
    metrics.increment_session_plans_late_join();
    metrics.increment_session_plans_late_join();
    metrics.increment_session_plans_late_join();
    metrics.record_topology_selected(Topology::Host);
    metrics.record_transport_selected(Transport::Direct);
    metrics.record_topology_selected(Topology::Relay);
    metrics.record_transport_selected(Transport::Relay);
    metrics.record_p2p_established();
    metrics.record_relay_fallback();
    metrics.increment_signals_relayed();
    metrics.add_turn_credentials_issued(3);
    for _ in 0..5 {
        metrics.record_transport_status_fanout();
    }
    for _ in 0..6 {
        metrics.increment_ice_pregather_emitted();
    }
    for _ in 0..7 {
        metrics.increment_seat_fills_rejected_incompatible();
    }
    metrics.add_mixed_path_members_observed(8);

    let snapshot = metrics.snapshot().await;
    let rendered = render(&snapshot);

    // Each new metric name must be present with its exact HELP, a TYPE
    // counter line, and its value. Exact HELP assertions keep operator
    // semantics from drifting (for example, best-effort dispatch is not
    // guaranteed end-to-end delivery).
    let expectations = [
        (
            "signal_fish_transport_session_plans_emitted_total",
            "Finalization-time v3 SessionPlan publications, including relay-floor plans (one per room with v3 recipients)",
            1u64,
        ),
        (
            "signal_fish_transport_session_replans_emitted_total",
            "Mid-session host re-plan events (departure failover or late-join self-heal; one per event, not per recipient)",
            2,
        ),
        (
            "signal_fish_transport_session_plans_late_join_total",
            "SessionPlans delivered to late joiners or reconnectors of already-active sessions",
            4,
        ),
        (
            "signal_fish_transport_topology_mesh_selected_total",
            "Finalized rooms whose chosen session topology was mesh",
            1,
        ),
        (
            "signal_fish_transport_topology_host_selected_total",
            "Finalized rooms whose chosen session topology was host",
            1,
        ),
        (
            "signal_fish_transport_topology_relay_selected_total",
            "Finalized rooms that resolved to the relay floor topology",
            1,
        ),
        (
            "signal_fish_transport_webrtc_selected_total",
            "Finalized rooms whose chosen data-path transport was webrtc",
            1,
        ),
        (
            "signal_fish_transport_direct_selected_total",
            "Finalized rooms whose chosen data-path transport was direct",
            1,
        ),
        (
            "signal_fish_transport_relay_selected_total",
            "Finalized rooms that resolved to the relay floor transport",
            1,
        ),
        (
            "signal_fish_transport_p2p_established_total",
            "First TransportStatus reports or state transitions clients reported as established P2P",
            1,
        ),
        (
            "signal_fish_transport_relay_fallback_total",
            "First TransportStatus reports or state transitions clients reported as relay fallback",
            1,
        ),
        (
            "signal_fish_transport_signals_relayed_total",
            "Opaque WebRTC Signal messages accepted for best-effort dispatch to same-room WebRTC peers",
            1,
        ),
        (
            "signal_fish_transport_turn_credentials_issued_total",
            "Ephemeral TURN credentials minted into SessionPlans and pre-gather RoomJoined/Reconnected ICE lists",
            3,
        ),
        (
            "signal_fish_transport_status_fanout_total",
            "PeerTransportStatus fan-out events: accepted TransportStatus state changes from in-room clients fanned out to v3 room peers (one per event, not per recipient)",
            5,
        ),
        (
            "signal_fish_transport_ice_pregather_emitted_total",
            "RoomJoined/Reconnected payloads that carried a non-empty ICE pre-gather list (one per carrying payload, counted when the list is composed into the baseline before its delivery outcome is known; a baseline later rolled back as undeliverable remains counted — see messages_dropped/rollback warnings for delivery failures)",
            6,
        ),
        (
            "signal_fish_transport_seat_fills_rejected_incompatible_total",
            "Seat-fill joins rejected because the room's finalized non-relay session requires capabilities the joiner did not negotiate (ROOM_SESSION_INCOMPATIBLE)",
            7,
        ),
        (
            "signal_fish_transport_mixed_path_members_observed_total",
            "Seated members observed during non-relay plan publications whose capabilities exclude the session pair (empty-peer mixed-path membership, e.g. a drifted reconnect)",
            8,
        ),
    ];

    for (name, help, value) in expectations {
        assert!(
            rendered.contains(&format!("# HELP {name} {help}")),
            "missing exact HELP line for {name}"
        );
        assert!(
            rendered.contains(&format!("# TYPE {name} counter")),
            "missing TYPE counter line for {name}"
        );
        assert!(
            rendered.contains(&format!("{name} {value}")),
            "missing value line `{name} {value}`"
        );
    }

    // Sanity: the body lines (non-comment) are well-formed `name value` pairs.
    for line in rendered.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split(' ').collect();
        assert_eq!(
            parts.len(),
            2,
            "exposition body line must be `name value`: {line:?}"
        );
        assert!(
            parts[1].parse::<f64>().is_ok(),
            "metric value must be numeric: {line:?}"
        );
    }
}
