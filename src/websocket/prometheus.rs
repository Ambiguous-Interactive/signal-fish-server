use crate::metrics::{MetricsSnapshot, OperationLatencyMetrics};
use crate::server::{LiveStateSample, OutboundQueueSample};
use crate::websocket::SocketIoSample;
use jiff::Timestamp;

/// Render unified metrics snapshot into Prometheus text exposition format.
///
/// `queue_sample` is the scrape-time outbound-queue posture (total resident
/// items, oldest resident item), `live` the scrape-time live-state counts
/// (rooms, occupants, pending publications, pending reconnections, replay
/// rings), and `now` the scrape instant the queue age is measured against:
/// these gauges are sampled when the endpoint is hit and never maintained
/// on the write path. `socket_io` is the process-wide accepted-socket
/// counter read. Rendered for every caller so an endpoint cannot drop
/// them.
pub(crate) fn render_prometheus_metrics(
    snapshot: &MetricsSnapshot,
    queue_sample: &OutboundQueueSample,
    live: &LiveStateSample,
    socket_io: &SocketIoSample,
    now: tokio::time::Instant,
) -> String {
    use std::fmt::{Display, Write};

    fn write_metric(
        buf: &mut String,
        name: &str,
        help: &str,
        metric_type: &str,
        value: impl Display,
    ) {
        let _ = writeln!(buf, "# HELP {name} {help}");
        let _ = writeln!(buf, "# TYPE {name} {metric_type}");
        let _ = writeln!(buf, "{name} {value}");
    }

    fn counter(buf: &mut String, name: &str, help: &str, value: u64) {
        write_metric(buf, name, help, "counter", value);
    }

    fn gauge(buf: &mut String, name: &str, help: &str, value: u64) {
        write_metric(buf, name, help, "gauge", value);
    }

    fn gauge_f64(buf: &mut String, name: &str, help: &str, value: f64) {
        write_metric(buf, name, help, "gauge", value);
    }

    fn emit_latency_metrics(
        buf: &mut String,
        metric_prefix: &str,
        description: &str,
        metrics: &OperationLatencyMetrics,
    ) {
        if let Some(value) = metrics.average_ms {
            gauge_f64(
                buf,
                &format!("{metric_prefix}_average_ms"),
                &format!("Average {description} latency in milliseconds"),
                value,
            );
        }
        if let Some(value) = metrics.p50_ms {
            gauge_f64(
                buf,
                &format!("{metric_prefix}_p50_ms"),
                &format!("p50 {description} latency in milliseconds"),
                value,
            );
        }
        if let Some(value) = metrics.p95_ms {
            gauge_f64(
                buf,
                &format!("{metric_prefix}_p95_ms"),
                &format!("p95 {description} latency in milliseconds"),
                value,
            );
        }
        if let Some(value) = metrics.p99_ms {
            gauge_f64(
                buf,
                &format!("{metric_prefix}_p99_ms"),
                &format!("p99 {description} latency in milliseconds"),
                value,
            );
        }
        if let Some(value) = metrics.min_ms {
            gauge_f64(
                buf,
                &format!("{metric_prefix}_min_ms"),
                &format!("Minimum observed {description} latency in milliseconds"),
                value,
            );
        }
        if let Some(value) = metrics.max_ms {
            gauge_f64(
                buf,
                &format!("{metric_prefix}_max_ms"),
                &format!("Maximum observed {description} latency in milliseconds"),
                value,
            );
        }
        counter(
            buf,
            &format!("{metric_prefix}_samples_total"),
            &format!("Total samples recorded for {description} latency calculations"),
            metrics.sample_count,
        );
    }

    let mut buf = String::new();

    counter(
        &mut buf,
        "signal_fish_connections_total",
        "Total connections accepted since startup",
        snapshot.connections.total_connections,
    );
    gauge(
        &mut buf,
        "signal_fish_connections_active",
        "Number of currently active connections",
        snapshot.connections.active_connections,
    );
    counter(
        &mut buf,
        "signal_fish_connections_disconnections_total",
        "Total connection closures observed since startup",
        snapshot.connections.disconnections,
    );
    counter(
        &mut buf,
        "signal_fish_websocket_upgrade_attempts_total",
        "HTTP requests that reached the Signal Fish WebSocket upgrade handler",
        snapshot.connections.websocket_upgrades.attempts,
    );
    let _ = writeln!(
        buf,
        "# HELP signal_fish_websocket_upgrade_outcomes_total Application-handled WebSocket upgrade outcomes; at quiescence their sum equals upgrade attempts"
    );
    let _ = writeln!(
        buf,
        "# TYPE signal_fish_websocket_upgrade_outcomes_total counter"
    );
    for (outcome, value) in [
        ("accepted", snapshot.connections.websocket_upgrades.accepted),
        (
            "rejected_origin",
            snapshot.connections.websocket_upgrades.rejected_origin,
        ),
        (
            "rejected_draining",
            snapshot.connections.websocket_upgrades.rejected_draining,
        ),
        (
            "rejected_token_binding_offer",
            snapshot
                .connections
                .websocket_upgrades
                .rejected_token_binding_offer,
        ),
        (
            "rejected_token_binding_negotiation",
            snapshot
                .connections
                .websocket_upgrades
                .rejected_token_binding_negotiation,
        ),
        (
            "rejected_server_fault",
            snapshot
                .connections
                .websocket_upgrades
                .rejected_server_fault,
        ),
    ] {
        let _ = writeln!(
            buf,
            "signal_fish_websocket_upgrade_outcomes_total{{outcome=\"{outcome}\"}} {value}"
        );
    }
    counter(
        &mut buf,
        "signal_fish_websocket_upgrades_failed_after_accept_total",
        "Accepted upgrades whose socket handover failed after the 101 response; the client saw a successful upgrade but no connection existed (excluded from the outcome-sum conservation boundary)",
        snapshot
            .connections
            .websocket_upgrades
            .failed_after_accept,
    );
    counter(
        &mut buf,
        "signal_fish_websocket_messages_dropped_total",
        "Server messages that could not be delivered: abandoned together with a slow-consumer or already-closing connection, abandoned when their backpressured delivery wait was cancelled (for example by shutdown drain; the recipient is not at fault), or replaced by an error frame because a binary payload could not be converted for the recipient",
        snapshot.connections.websocket_messages_dropped,
    );
    counter(
        &mut buf,
        "signal_fish_websocket_backpressure_events_total",
        "Times a full outbound queue forced delivery to wait for capacity; the wait may still end in delivery or in a loss accounted by signal_fish_websocket_messages_dropped_total or signal_fish_websocket_deliveries_channel_closed_total",
        snapshot.connections.websocket_backpressure_events,
    );
    // Outbound-queue posture, sampled when this endpoint is scraped (never
    // maintained on the write path): the capacity campaign's queue-depth and
    // queue-age observables.
    gauge(
        &mut buf,
        "signal_fish_websocket_queue_depth",
        "Items currently resident across every live classified outbound queue, summed at scrape time",
        queue_sample.total_depth,
    );
    gauge(
        &mut buf,
        "signal_fish_websocket_queue_oldest_age_milliseconds",
        "Age in milliseconds of the oldest item resident in any live classified outbound queue at scrape time; 0 when nothing is queued",
        queue_sample.oldest_age_millis(now),
    );
    // Live-state posture, sampled when this endpoint is scraped (never
    // maintained on the write path): the capacity campaign's live-object
    // observables. `None` (backend cannot answer cheaply) renders as an
    // explicit absence, never a fabricated zero.
    let mut live_gauge = |name: &'static str, help: &'static str, value: Option<u64>| {
        if let Some(value) = value {
            gauge(&mut buf, name, help, value);
        }
    };
    live_gauge(
        "signal_fish_rooms_live",
        "Rooms live in storage at scrape time (occupied or empty)",
        live.rooms,
    );
    live_gauge(
        "signal_fish_room_occupants_live",
        "Seated occupants (players and spectators) across all live rooms at scrape time",
        live.occupants,
    );
    live_gauge(
        "signal_fish_cleanup_pending_publications",
        "Rooms in the pending-publication lifecycle (in-flight creation or awaiting repair) at scrape time",
        live.pending_publications,
    );
    live_gauge(
        "signal_fish_reconnection_pending",
        "Players holding a pending reconnection record (disconnected, awaiting claim or cleanup) at scrape time",
        live.pending_reconnections,
    );
    live_gauge(
        "signal_fish_replay_rooms_retained",
        "Rooms holding a reconnection replay ring at scrape time",
        live.replay_rooms,
    );
    live_gauge(
        "signal_fish_replay_events_retained",
        "Replayable control events buffered across all replay rings at scrape time",
        live.replay_events,
    );
    counter(
        &mut buf,
        "signal_fish_websocket_slow_consumer_disconnects_total",
        "Connections force-closed because outbound delivery could not make accountable progress",
        snapshot.connections.websocket_slow_consumer_disconnects,
    );
    counter(
        &mut buf,
        "signal_fish_websocket_shutdown_disconnects_total",
        "Registered connections closed with the server-initiated shutdown close (code 4000): the drain close fan-out plus closes a drain superseded",
        snapshot.connections.websocket_shutdown_disconnects,
    );
    counter(
        &mut buf,
        "signal_fish_websocket_zero_frame_timeout_disconnects_total",
        "Deadline cuts whose session never received a frame: the upgrade succeeded but no client data ever arrived; the cut's log line carries the upgrade request_id",
        snapshot.connections.websocket_zero_frame_timeout_disconnects,
    );
    counter(
        &mut buf,
        "signal_fish_websocket_ping_timeouts_total",
        "Server-initiated WebSocket pings that missed their matching Pong deadline",
        snapshot.connections.websocket_ping_timeouts,
    );
    counter(
        &mut buf,
        "signal_fish_websocket_ping_probes_skipped_activity_total",
        "Scheduled WebSocket liveness probes skipped because inbound activity already proved liveness",
        snapshot.connections.websocket_ping_probes_skipped_activity,
    );
    counter(
        &mut buf,
        "signal_fish_websocket_ping_probes_cancelled_activity_total",
        "Outstanding WebSocket liveness probes cancelled by inbound activity or completed outbound application writes",
        snapshot
            .connections
            .websocket_ping_probes_cancelled_activity,
    );
    {
        let flushes = &snapshot.connections.websocket_flush_frames;
        let name = "signal_fish_websocket_flush_frames";
        let _ = writeln!(
            buf,
            "# HELP {name} Frames each live write of queued items flushed to the socket; a coalesced write carries up to 16 frames and a single-item write 1; close flushes, Pings, close frames and unsupported-format reports do not count"
        );
        let _ = writeln!(buf, "# TYPE {name} histogram");
        for (bound, cumulative) in crate::metrics::FLUSH_FRAME_BUCKETS
            .iter()
            .zip(flushes.cumulative_buckets)
        {
            let _ = writeln!(buf, "{name}_bucket{{le=\"{bound}\"}} {cumulative}");
        }
        let _ = writeln!(buf, "{name}_bucket{{le=\"+Inf\"}} {}", flushes.count);
        let _ = writeln!(buf, "{name}_sum {}", flushes.frames);
        let _ = writeln!(buf, "{name}_count {}", flushes.count);
    }
    emit_latency_metrics(
        &mut buf,
        "signal_fish_websocket_ping_rtt",
        "server-initiated WebSocket ping round-trip",
        &snapshot.connections.websocket_ping_rtt,
    );
    // Delivery conservation counters: together with the drop counter above,
    // enqueued + channel_closed + canceled <= attempts <=
    // enqueued + channel_closed + canceled + dropped at any quiescent point
    // (drops also cover messages abandoned after enqueue).
    counter(
        &mut buf,
        "signal_fish_websocket_delivery_attempts_total",
        "Delivery attempts routed through reliable server delivery paths (one per message per recipient)",
        snapshot.connections.websocket_delivery_attempts,
    );
    counter(
        &mut buf,
        "signal_fish_websocket_deliveries_enqueued_total",
        "Delivery attempts enqueued on the recipient's outbound queue (fast path or after backpressure)",
        snapshot.connections.websocket_deliveries_enqueued,
    );
    counter(
        &mut buf,
        "signal_fish_websocket_deliveries_channel_closed_total",
        "Delivery attempts that found the recipient's connection already closing (a normal disconnect race, not a delivery fault)",
        snapshot.connections.websocket_deliveries_channel_closed,
    );
    counter(
        &mut buf,
        "signal_fish_websocket_deliveries_canceled_total",
        "Conditional delivery attempts canceled before enqueue because the commit condition no longer held: shutdown drain, caller predicate, or recipient snapshot (not a delivery fault)",
        snapshot.connections.websocket_deliveries_canceled,
    );
    let _ = writeln!(
        buf,
        "# HELP signal_fish_websocket_delivery_class_outcomes_total Per-class accountable game-data outcomes; at quiescence attempted equals the sum of terminal outcomes for each class"
    );
    let _ = writeln!(
        buf,
        "# TYPE signal_fish_websocket_delivery_class_outcomes_total counter"
    );
    for (class, metrics) in [
        ("reliable", &snapshot.connections.delivery_by_class.reliable),
        ("latest", &snapshot.connections.delivery_by_class.latest),
        ("volatile", &snapshot.connections.delivery_by_class.volatile),
    ] {
        for (outcome, value) in [
            ("attempted", metrics.attempted),
            ("delivered", metrics.delivered),
            ("superseded", metrics.superseded),
            ("dropped_full", metrics.dropped_full),
            ("dropped", metrics.dropped),
            ("abandoned", metrics.abandoned),
            ("unsupported_format", metrics.unsupported_format),
        ] {
            let _ = writeln!(
                buf,
                "signal_fish_websocket_delivery_class_outcomes_total{{class=\"{class}\",outcome=\"{outcome}\"}} {value}"
            );
        }
    }

    let codecs = &snapshot.connections.game_data_codecs;
    let _ = writeln!(
        buf,
        "# HELP signal_fish_game_data_codec_frames_relayed_total Admitted game-data codec frames by codec, one per frame (#2057)"
    );
    let _ = writeln!(
        buf,
        "# TYPE signal_fish_game_data_codec_frames_relayed_total counter"
    );
    for codec in crate::protocol::compact::GameDataCodec::ALL {
        let _ = writeln!(
            buf,
            "signal_fish_game_data_codec_frames_relayed_total{{codec=\"{}\"}} {}",
            codec.as_str(),
            codecs.relayed(codec)
        );
    }
    let _ = writeln!(
        buf,
        "# HELP signal_fish_game_data_codec_frames_withheld_total Codec frame deliveries withheld from one recipient, by reason: codec not negotiated, format differs, or stream barrier (#2057)"
    );
    let _ = writeln!(
        buf,
        "# TYPE signal_fish_game_data_codec_frames_withheld_total counter"
    );
    for reason in crate::metrics::CodecWithholdReason::ALL {
        let _ = writeln!(
            buf,
            "signal_fish_game_data_codec_frames_withheld_total{{reason=\"{}\"}} {}",
            reason.as_str(),
            codecs.withheld(reason)
        );
    }
    let _ = writeln!(
        buf,
        "# HELP signal_fish_game_data_codec_resync_requests_total GameDataCodecResync requests by outcome: relayed, rate_limited, or dropped (#2057)"
    );
    let _ = writeln!(
        buf,
        "# TYPE signal_fish_game_data_codec_resync_requests_total counter"
    );
    for outcome in crate::metrics::CodecResyncOutcome::ALL {
        let _ = writeln!(
            buf,
            "signal_fish_game_data_codec_resync_requests_total{{outcome=\"{}\"}} {}",
            outcome.as_str(),
            codecs.resync(outcome)
        );
    }

    counter(
        &mut buf,
        "signal_fish_rooms_created_total",
        "Total rooms created since startup",
        snapshot.rooms.rooms_created,
    );
    counter(
        &mut buf,
        "signal_fish_rooms_joined_total",
        "Total room joins processed since startup",
        snapshot.rooms.rooms_joined,
    );
    counter(
        &mut buf,
        "signal_fish_rooms_deleted_total",
        "Total rooms deleted since startup",
        snapshot.rooms.rooms_deleted,
    );
    counter(
        &mut buf,
        "signal_fish_room_cap_lock_acquisitions_total",
        "Successful acquisitions of the per-game room-cap distributed lock",
        snapshot.rooms.room_cap_lock_acquisitions,
    );
    counter(
        &mut buf,
        "signal_fish_room_cap_lock_failures_total",
        "Failed attempts to acquire the per-game room-cap distributed lock",
        snapshot.rooms.room_cap_lock_failures,
    );
    counter(
        &mut buf,
        "signal_fish_room_cap_denials_total",
        "Room creation attempts rejected because the per-game room cap was reached",
        snapshot.rooms.room_cap_denials,
    );

    counter(
        &mut buf,
        "signal_fish_rate_limit_rejections_total",
        "Total requests rejected by rate limiting",
        snapshot.rate_limiting.rate_limit_rejections,
    );
    counter(
        &mut buf,
        "signal_fish_rate_limit_auth_rejections_total",
        "Public app-ID handshakes rejected by the per-app rate limit",
        snapshot.rate_limiting.auth_rejections,
    );
    counter(
        &mut buf,
        "signal_fish_rate_limit_room_creation_rejections_total",
        "Room creations rejected by the room-creation rate limit",
        snapshot.rate_limiting.room_creation_rejections,
    );
    counter(
        &mut buf,
        "signal_fish_rate_limit_join_attempt_rejections_total",
        "Room joins or creations rejected by the shared join-attempt rate limit",
        snapshot.rate_limiting.join_attempt_rejections,
    );
    counter(
        &mut buf,
        "signal_fish_rate_limit_signal_rejections_total",
        "Validated signaling operations rejected by their rate limit",
        snapshot.rate_limiting.signal_rejections,
    );
    counter(
        &mut buf,
        "signal_fish_rate_limit_signal_error_rejections_total",
        "Rejected signaling attempts whose detailed error was replaced by a rate-limit error",
        snapshot.rate_limiting.signal_error_rejections,
    );
    counter(
        &mut buf,
        "signal_fish_rate_limit_relay_bandwidth_rejections_total",
        "Game-data frames rejected because the sender's relay byte budget was exhausted",
        snapshot.rate_limiting.relay_bandwidth_rejections,
    );
    counter(
        &mut buf,
        "signal_fish_rate_limit_relay_room_bandwidth_rejections_total",
        "Game-data frames rejected because the relaying room's aggregate relay byte ceiling was exhausted",
        snapshot.rate_limiting.relay_room_bandwidth_rejections,
    );
    counter(
        &mut buf,
        "signal_fish_rate_limit_inbound_error_reply_rejections_total",
        "Connections closed for exhausting their per-window inbound error-reply budget",
        snapshot.rate_limiting.inbound_error_reply_rejections,
    );
    counter(
        &mut buf,
        "signal_fish_relay_bytes_total",
        "Sender-side game-data payload bytes admitted onto the relay path",
        snapshot.players.relay_bytes_total,
    );
    counter(
        &mut buf,
        "signal_fish_websocket_egress_bytes_total",
        "Recipient-side application payload bytes written to client sockets: the fan-out twin of signal_fish_relay_bytes_total, charged per successfully written application frame (control frames carry no application payload)",
        snapshot.connections.websocket_egress_bytes,
    );
    for (name, help, value) in [
        (
            "signal_fish_socket_writes_total",
            "Write calls that wrote at least one byte on accepted TCP sockets in this process, below TLS, HTTP, and WebSocket framing; a partial write counts once",
            socket_io.writes,
        ),
        (
            "signal_fish_socket_write_bytes_total",
            "Bytes written by the calls counted in signal_fish_socket_writes_total",
            socket_io.write_bytes,
        ),
        (
            "signal_fish_socket_reads_total",
            "Read calls that returned at least one byte on accepted TCP sockets in this process, below TLS, HTTP, and WebSocket framing; end of stream does not count",
            socket_io.reads,
        ),
        (
            "signal_fish_socket_read_bytes_total",
            "Bytes read by the calls counted in signal_fish_socket_reads_total",
            socket_io.read_bytes,
        ),
        (
            "signal_fish_tls_kernel_connections_total",
            "TLS connections whose record layer moved to the kernel after the handshake (security.transport.tls.kernel_tls)",
            crate::security::KERNEL_TLS.moved(),
        ),
        (
            "signal_fish_tls_kernel_kept_total",
            "TLS connections that stayed in user space although security.transport.tls.kernel_tls is on: a kernel without TLS support, TLS 1.2, a cipher suite the kernel does not take, or a peer that was closing",
            crate::security::KERNEL_TLS.kept(),
        ),
    ] {
        counter(&mut buf, name, help, value);
    }
    // Per-application attribution (issue #530). Labeled series over a map
    // bounded by the configured allowlist (open-mode IDs are client-chosen
    // labels and are never attributed), so cardinality is deployment-bounded.
    let _ = writeln!(
        buf,
        "# HELP signal_fish_relay_app_bytes_total Sender-side game-data payload bytes admitted onto the relay path, attributed to the authenticated application"
    );
    let _ = writeln!(buf, "# TYPE signal_fish_relay_app_bytes_total counter");
    for (app_id, bytes) in &snapshot.players.app_relay_bytes {
        let _ = writeln!(
            buf,
            "signal_fish_relay_app_bytes_total{{app_id=\"{app_id}\"}} {bytes}"
        );
    }
    // Slow-consumer eviction attribution (issue #530): the sender of the
    // reliable-class frame that initiated each recipient's close, bounded
    // by live sender connections that evicted a recipient.
    let _ = writeln!(
        buf,
        "# HELP signal_fish_websocket_slow_consumer_eviction_attributions_total Slow-consumer disconnections attributed to the sender of the reliable-class frame that initiated the recipient's close"
    );
    let _ = writeln!(
        buf,
        "# TYPE signal_fish_websocket_slow_consumer_eviction_attributions_total counter"
    );
    for (sender, evictions) in &snapshot.connections.slow_consumer_eviction_attributions {
        let _ = writeln!(
            buf,
            "signal_fish_websocket_slow_consumer_eviction_attributions_total{{sender=\"{sender}\"}} {evictions}"
        );
    }

    counter(
        &mut buf,
        "signal_fish_latency_clamped_samples_total",
        "Latency samples that exceeded the histogram tracking range",
        snapshot.performance.latency_histogram_clamped_samples,
    );

    gauge(
        &mut buf,
        "signal_fish_players_active",
        "Number of players currently marked as active",
        snapshot
            .players
            .players_joined
            .saturating_sub(snapshot.players.players_left),
    );
    counter(
        &mut buf,
        "signal_fish_players_joined_total",
        "Total players joined since startup",
        snapshot.players.players_joined,
    );
    counter(
        &mut buf,
        "signal_fish_players_left_total",
        "Total players disconnected since startup",
        snapshot.players.players_left,
    );
    counter(
        &mut buf,
        "signal_fish_game_data_messages_total",
        "Total game data messages accepted for room relay",
        snapshot.players.game_data_messages,
    );
    counter(
        &mut buf,
        "signal_fish_reconnection_tokens_issued_total",
        "Total reconnection tokens minted for disconnected players",
        snapshot.reconnection.tokens_issued,
    );
    gauge(
        &mut buf,
        "signal_fish_reconnection_sessions_active",
        "Number of disconnected players awaiting reconnection",
        snapshot.reconnection.sessions_active,
    );
    counter(
        &mut buf,
        "signal_fish_reconnection_validation_failures_total",
        "Total reconnection attempts rejected due to invalid tokens or expirations",
        snapshot.reconnection.validations_failed,
    );
    counter(
        &mut buf,
        "signal_fish_reconnection_completions_total",
        "Total reconnections completed successfully",
        snapshot.reconnection.completions,
    );
    counter(
        &mut buf,
        "signal_fish_reconnection_events_buffered_total",
        "Total lobby events buffered for reconnecting players",
        snapshot.reconnection.events_buffered,
    );
    counter(
        &mut buf,
        "signal_fish_reconnection_events_evicted_total",
        "Control events evicted from a replay ring while a reconnection was pending (that player's missed_events arrives truncated)",
        snapshot.reconnection.events_evicted,
    );
    counter(
        &mut buf,
        "signal_fish_distributed_lock_release_failures_total",
        "Total distributed-lock releases that failed because the handle was stale or the release errored",
        snapshot.distributed_lock.release_failures,
    );
    counter(
        &mut buf,
        "signal_fish_distributed_lock_renewal_failures_total",
        "Total lease renewals that found the lease expired or stolen mid-hold (cap checks ran best-effort in that window)",
        snapshot.distributed_lock.renewal_failures,
    );
    counter(
        &mut buf,
        "signal_fish_distributed_lock_cleanup_runs_total",
        "Total successful cleanup executions for distributed locks",
        snapshot.distributed_lock.cleanup_runs,
    );
    counter(
        &mut buf,
        "signal_fish_distributed_lock_cleanup_removed_total",
        "Total expired distributed locks removed via cleanup",
        snapshot.distributed_lock.cleanup_removed,
    );

    counter(
        &mut buf,
        "signal_fish_cleanup_empty_rooms_total",
        "Total rooms deleted because they were empty past the configured timeout",
        snapshot.cleanup.empty_rooms_cleaned,
    );
    counter(
        &mut buf,
        "signal_fish_cleanup_inactive_rooms_total",
        "Total rooms deleted because they stayed inactive despite players",
        snapshot.cleanup.inactive_rooms_cleaned,
    );
    counter(
        &mut buf,
        "signal_fish_cleanup_expired_players_total",
        "Total players disconnected by the cleanup task after missing heartbeats",
        snapshot.cleanup.expired_players_cleaned,
    );
    counter(
        &mut buf,
        "signal_fish_maintenance_sweeps_total",
        "Completed maintenance (cleanup) sweeps since startup; a counter that stops advancing means the cleanup task is not running",
        snapshot.cleanup.maintenance_sweeps_total,
    );
    gauge(
        &mut buf,
        "signal_fish_maintenance_last_duration_milliseconds",
        "Wall duration in milliseconds of the most recent completed maintenance sweep; growth with occupancy is the maintenance-complexity signal",
        snapshot.cleanup.maintenance_last_duration_millis,
    );

    counter(
        &mut buf,
        "signal_fish_cross_instance_messages_total",
        "Reserved remote-coordination envelopes processed (zero for the shipped in-memory backend)",
        snapshot.cross_instance.cross_instance_messages,
    );
    counter(
        &mut buf,
        "signal_fish_cross_instance_membership_updates_published_total",
        "Reserved membership updates published to a remote-coordination backend",
        snapshot.cross_instance.remote_membership_updates_published,
    );
    counter(
        &mut buf,
        "signal_fish_cross_instance_membership_updates_received_total",
        "Reserved membership updates consumed from a remote-coordination backend",
        snapshot.cross_instance.remote_membership_updates_received,
    );
    counter(
        &mut buf,
        "signal_fish_cross_instance_membership_known_broadcasts_total",
        "Reserved room broadcasts sent to known remote members",
        snapshot.cross_instance.remote_membership_known_broadcasts,
    );
    counter(
        &mut buf,
        "signal_fish_cross_instance_membership_forced_broadcasts_total",
        "Reserved remote broadcasts sent without cached membership information",
        snapshot.cross_instance.remote_membership_forced_broadcasts,
    );
    counter(
        &mut buf,
        "signal_fish_cross_instance_membership_skipped_broadcasts_total",
        "Reserved remote broadcasts skipped because no listeners are known",
        snapshot.cross_instance.remote_membership_skipped_broadcasts,
    );

    counter(
        &mut buf,
        "signal_fish_transport_session_plans_emitted_total",
        "Finalization-time v3 SessionPlan publications, including relay-floor plans (one per room with v3 recipients)",
        snapshot.transport.session_plans_emitted,
    );
    counter(
        &mut buf,
        "signal_fish_transport_session_replans_emitted_total",
        "Mid-session host re-plan events (departure failover or late-join self-heal; one per event, not per recipient)",
        snapshot.transport.session_replans_emitted,
    );
    counter(
        &mut buf,
        "signal_fish_transport_session_plans_late_join_total",
        "SessionPlans delivered to late joiners or reconnectors of already-active sessions",
        snapshot.transport.session_plans_late_join,
    );
    counter(
        &mut buf,
        "signal_fish_transport_topology_mesh_selected_total",
        "Finalized rooms whose chosen session topology was mesh",
        snapshot.transport.topology_mesh_selected,
    );
    counter(
        &mut buf,
        "signal_fish_transport_topology_host_selected_total",
        "Finalized rooms whose chosen session topology was host",
        snapshot.transport.topology_host_selected,
    );
    counter(
        &mut buf,
        "signal_fish_transport_topology_relay_selected_total",
        "Finalized rooms that resolved to the relay floor topology",
        snapshot.transport.topology_relay_selected,
    );
    counter(
        &mut buf,
        "signal_fish_transport_webrtc_selected_total",
        "Finalized rooms whose chosen data-path transport was webrtc",
        snapshot.transport.transport_webrtc_selected,
    );
    counter(
        &mut buf,
        "signal_fish_transport_direct_selected_total",
        "Finalized rooms whose chosen data-path transport was direct",
        snapshot.transport.transport_direct_selected,
    );
    counter(
        &mut buf,
        "signal_fish_transport_relay_selected_total",
        "Finalized rooms that resolved to the relay floor transport",
        snapshot.transport.transport_relay_selected,
    );
    counter(
        &mut buf,
        "signal_fish_transport_p2p_established_total",
        "First TransportStatus reports or state transitions clients reported as established P2P",
        snapshot.transport.p2p_established,
    );
    counter(
        &mut buf,
        "signal_fish_transport_relay_fallback_total",
        "First TransportStatus reports or state transitions clients reported as relay fallback",
        snapshot.transport.relay_fallback,
    );
    counter(
        &mut buf,
        "signal_fish_transport_signals_relayed_total",
        "Opaque WebRTC Signal messages accepted for best-effort dispatch to same-room WebRTC peers",
        snapshot.transport.signals_relayed,
    );
    counter(
        &mut buf,
        "signal_fish_transport_turn_credentials_issued_total",
        "Ephemeral TURN credentials minted into SessionPlans and pre-gather RoomJoined/Reconnected ICE lists",
        snapshot.transport.turn_credentials_issued,
    );
    counter(
        &mut buf,
        "signal_fish_transport_status_fanout_total",
        "PeerTransportStatus fan-out events: accepted TransportStatus state changes from in-room clients fanned out to v3 room peers (one per event, not per recipient)",
        snapshot.transport.transport_status_fanout,
    );
    counter(
        &mut buf,
        "signal_fish_transport_ice_pregather_emitted_total",
        "RoomJoined/Reconnected payloads that carried a non-empty ICE pre-gather list (one per carrying payload, counted when the list is composed into the baseline before its delivery outcome is known; a baseline later rolled back as undeliverable remains counted — see messages_dropped/rollback warnings for delivery failures)",
        snapshot.transport.ice_pregather_emitted,
    );
    counter(
        &mut buf,
        "signal_fish_transport_seat_fills_rejected_incompatible_total",
        "Seat-fill joins rejected because the room's finalized non-relay session requires capabilities the joiner did not negotiate (ROOM_SESSION_INCOMPATIBLE)",
        snapshot.transport.seat_fills_rejected_incompatible,
    );
    counter(
        &mut buf,
        "signal_fish_transport_mixed_path_members_observed_total",
        "Seated members observed during non-relay plan publications whose capabilities exclude the session pair (empty-peer mixed-path membership, e.g. a drifted reconnect)",
        snapshot.transport.mixed_path_members_observed,
    );

    if snapshot.dashboard_cache.last_refresh_timestamp != 0 {
        // Wall clock (durable record): the gauge derives its value from the
        // cache's durable unix last-refresh stamp (scrape-time age in
        // seconds); the staleness decision itself is monotonic.
        let now = u64::try_from(Timestamp::now().as_second()).unwrap_or(0);
        gauge(
            &mut buf,
            "signal_fish_dashboard_cache_age_seconds",
            "Age of the cached dashboard metrics snapshot (absent until the first successful refresh)",
            now.saturating_sub(snapshot.dashboard_cache.last_refresh_timestamp),
        );
    }
    counter(
        &mut buf,
        "signal_fish_dashboard_cache_refreshes_total",
        "Total successful dashboard metrics cache refreshes",
        snapshot.dashboard_cache.refresh_count,
    );
    counter(
        &mut buf,
        "signal_fish_dashboard_cache_refresh_failures_total",
        "Total dashboard metrics cache refresh failures",
        snapshot.dashboard_cache.refresh_failures,
    );

    buf
}

#[cfg(test)]
mod tests {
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
                eprintln!(
                    "PROMTOOL environment variable not set; skipping promtool validation test."
                );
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
                && empty
                    .contains("# TYPE signal_fish_websocket_queue_oldest_age_milliseconds gauge"),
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
        assert!(app_lines
            .iter()
            .any(|line| *line
                == format!("signal_fish_relay_app_bytes_total{{app_id=\"{app_a}\"}} 500")));
        assert!(app_lines
            .iter()
            .any(|line| *line
                == format!("signal_fish_relay_app_bytes_total{{app_id=\"{app_b}\"}} 1000")));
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
}
