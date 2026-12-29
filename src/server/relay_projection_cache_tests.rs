use super::{
    relay_projection_cohort, relay_projection_summary, relay_projection_work_repeats,
    GameDataEncoding, InMemoryMessageCoordinator, RelayProjectionCohort::*,
};
use crate::coordination::outbound_queue::{DeliveryMessage, RecipientWireProfile};
use crate::coordination::{
    finish_backpressured_delivery_in_room, start_message_delivery_in_room, ClientDeliveryHandle,
    ConnectionCloseSignal, DeliveryOutcome, DeliveryStart,
};
use crate::metrics::ServerMetrics;
use crate::protocol::{PlayerId, ServerMessage};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use uuid::Uuid;

fn legacy(v3: bool, format: GameDataEncoding) -> RecipientWireProfile {
    RecipientWireProfile::legacy(v3, format)
}

fn compact(format: GameDataEncoding) -> RecipientWireProfile {
    RecipientWireProfile::compact(format)
}

#[test]
fn cache_is_created_only_when_projection_work_repeats() {
    assert!(!relay_projection_work_repeats([
        BinaryDirectV3,
        BinaryFallbackV3,
    ]));
    assert!(!relay_projection_work_repeats([TextV2, TextV3]));
    assert!(relay_projection_work_repeats([
        BinaryDirectV3,
        BinaryDirectV3,
    ]));
    assert!(relay_projection_work_repeats([
        BinaryFallbackV2,
        BinaryFallbackV3,
    ]));
    assert!(relay_projection_work_repeats([CompactText, CompactText]));
    assert!(!relay_projection_work_repeats([CompactText, TextV3]));
    assert!(relay_projection_work_repeats([
        CompactBinaryFallback,
        BinaryFallbackV3,
    ]));
    assert!(relay_projection_work_repeats([
        CompactBinaryDirect,
        CompactBinaryDirect,
    ]));

    let binary = ServerMessage::GameDataBinary {
        from_player: Uuid::nil(),
        encoding: GameDataEncoding::MessagePack,
        payload: vec![0xc1].into(),
        seq: Some(1),
        epoch: Some(1),
        class: None,
        key: None,
        sender_index: None,
        codec: None,
    };
    assert_eq!(
        relay_projection_cohort(&binary, legacy(true, GameDataEncoding::MessagePack)),
        Some(BinaryDirectV3)
    );
    assert_eq!(
        relay_projection_cohort(&binary, legacy(true, GameDataEncoding::Json)),
        Some(BinaryFallbackV3)
    );
    assert_eq!(
        relay_projection_cohort(&binary, compact(GameDataEncoding::MessagePack)),
        Some(CompactBinaryDirect)
    );
    assert_eq!(
        relay_projection_cohort(&binary, compact(GameDataEncoding::Json)),
        Some(CompactBinaryFallback)
    );

    for encoding in [
        GameDataEncoding::Json,
        GameDataEncoding::Rkyv,
        GameDataEncoding::Protobuf,
    ] {
        let raw_v2 = ServerMessage::GameDataBinary {
            from_player: Uuid::nil(),
            encoding,
            payload: vec![0x01].into(),
            seq: Some(1),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        assert_eq!(
            relay_projection_cohort(&raw_v2, legacy(false, encoding)),
            None,
            "v2 {encoding:?} raw passthrough has no reusable projection work"
        );
        assert_eq!(
            relay_projection_cohort(&raw_v2, legacy(true, encoding)),
            Some(BinaryDirectV3),
            "v3 {encoding:?} still needs its stamped MessagePack envelope cached"
        );
    }
}

#[test]
fn repeated_projection_scan_still_observes_a_later_legacy_recipient() {
    let summary =
        relay_projection_summary([(true, Some(TextV3)), (true, Some(TextV3)), (false, None)]);

    assert_eq!(summary, (true, false));
}

fn legacy_delivery_handle(
    capacity: usize,
) -> (ClientDeliveryHandle, mpsc::Receiver<Arc<ServerMessage>>) {
    let (sender, receiver) = mpsc::channel(capacity);
    (
        ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
        receiver,
    )
}

#[tokio::test(start_paused = true)]
async fn bulk_delivery_polls_every_full_wait_before_the_first_resolves() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let (fast, mut fast_receiver) = legacy_delivery_handle(1);
    let (first_full, mut first_full_receiver) = legacy_delivery_handle(1);
    let (second_full, mut second_full_receiver) = legacy_delivery_handle(1);
    for handle in [&first_full, &second_full] {
        handle
            .sender
            .try_send(Arc::new(ServerMessage::Pong), None)
            .expect("full-recipient prefill must fit");
    }

    let task = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            coordinator
                .deliver_to_all(
                    vec![
                        (PlayerId::from_u128(1), fast),
                        (PlayerId::from_u128(2), first_full),
                        (PlayerId::from_u128(3), second_full),
                    ],
                    Arc::new(ServerMessage::Pong),
                    None,
                )
                .await;
        })
    };

    for _ in 0..100 {
        if metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 2
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed),
        2,
        "both full recipients must begin their waits concurrently"
    );
    let fast_message = fast_receiver
        .try_recv()
        .expect("fast recipient must resolve before full queues drain");
    assert!(matches!(fast_message.as_ref(), ServerMessage::Pong));
    assert_eq!(
        metrics
            .websocket_deliveries_enqueued
            .load(Ordering::Relaxed),
        1,
        "only the fast recipient has landed before either full queue drains"
    );

    second_full_receiver
        .recv()
        .await
        .expect("second prefill must be readable");
    let mut second_delivery = None;
    for _ in 0..100 {
        match second_full_receiver.try_recv() {
            Ok(delivered) => {
                second_delivery = Some(delivered);
                break;
            }
            Err(mpsc::error::TryRecvError::Empty) => tokio::task::yield_now().await,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("second full recipient disconnected before delivery")
            }
        }
    }
    let second_delivery =
        second_delivery.expect("second full wait must progress while the first remains full");
    assert!(matches!(second_delivery.as_ref(), ServerMessage::Pong));
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        3
    );
    assert_eq!(
        metrics
            .websocket_deliveries_enqueued
            .load(Ordering::Relaxed),
        2,
        "the fast and independently drained recipients must be enqueued"
    );

    tokio::time::advance(Duration::from_millis(999)).await;
    assert!(
        !task.is_finished(),
        "the first full recipient retains the entire configured grace"
    );
    tokio::time::advance(Duration::from_millis(2)).await;
    task.await.expect("bulk delivery task must not panic");
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        1,
        "the still-full recipient must time out at the shared deadline"
    );
    let first_prefill = first_full_receiver
        .try_recv()
        .expect("the timed-out recipient's prefill remains queued");
    assert!(matches!(first_prefill.as_ref(), ServerMessage::Pong));
}

#[tokio::test(start_paused = true)]
async fn backpressured_bulk_delivery_releases_unrouted_healthy_recipient() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::clone(&metrics),
    ));
    let healthy_player = PlayerId::from_u128(1);
    let blocked_player = PlayerId::from_u128(2);
    let (healthy, mut healthy_receiver) = legacy_delivery_handle(1);
    let (blocked, _blocked_receiver) = legacy_delivery_handle(1);
    blocked
        .sender
        .try_send(Arc::new(ServerMessage::Pong), None)
        .expect("blocked-recipient prefill must fit");
    {
        let mut clients = coordinator.local_clients.write().await;
        clients.insert(healthy_player, healthy);
        clients.insert(blocked_player, blocked);
    }
    let recipients = coordinator
        .local_clients
        .read()
        .await
        .iter()
        .map(|(player_id, handle)| (*player_id, handle.clone()))
        .collect();

    let task = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            coordinator
                .deliver_to_all(recipients, Arc::new(ServerMessage::Pong), None)
                .await;
        })
    };

    for _ in 0..100 {
        if metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 1
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed),
        1,
        "blocked recipient must enter its capacity wait"
    );
    assert!(
        !task.is_finished(),
        "bulk delivery must still be waiting on the blocked recipient"
    );

    let removed = coordinator
        .local_clients
        .write()
        .await
        .remove(&healthy_player)
        .expect("healthy recipient must still be routed");
    drop(removed);
    let delivered = healthy_receiver
        .try_recv()
        .expect("healthy recipient must receive the broadcast");
    assert!(matches!(delivered.as_ref(), ServerMessage::Pong));
    let terminal = healthy_receiver.try_recv();
    assert!(
        matches!(terminal, Err(mpsc::error::TryRecvError::Disconnected)),
        "unrouting the healthy recipient must terminate its queue while an unrelated peer is \
         still backpressured"
    );

    task.abort();
    let task_error = task
        .await
        .expect_err("aborted blocked delivery must not complete normally");
    assert!(task_error.is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn backpressured_delivery_deadline_starts_when_full_is_observed() {
    let metrics = Arc::new(ServerMetrics::new());
    let player_id = PlayerId::from_u128(1);
    let (handle, _receiver) = legacy_delivery_handle(1);
    handle
        .sender
        .try_send(Arc::new(ServerMessage::Pong), None)
        .expect("prefill must fit");
    let pending = match start_message_delivery_in_room(
        &metrics,
        Duration::from_secs(1),
        &player_id,
        &handle,
        DeliveryMessage::new(Arc::new(ServerMessage::Pong)),
        None,
    ) {
        DeliveryStart::Backpressured(pending) => pending,
        DeliveryStart::Complete(outcome) => {
            panic!("full queue unexpectedly completed with {outcome:?}")
        }
    };

    tokio::time::advance(Duration::from_millis(900)).await;
    let task_metrics = Arc::clone(&metrics);
    let task =
        tokio::spawn(
            async move { finish_backpressured_delivery_in_room(&task_metrics, pending).await },
        );
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(101)).await;

    assert_eq!(
        task.await.expect("deadline task must not panic").2,
        DeliveryOutcome::SlowConsumer,
        "only the unspent portion of the original grace may remain"
    );
}

#[tokio::test(start_paused = true)]
async fn unrepresentable_backpressure_deadline_waits_for_capacity() {
    let metrics = Arc::new(ServerMetrics::new());
    let player_id = PlayerId::from_u128(1);
    let (handle, mut receiver) = legacy_delivery_handle(1);
    handle
        .sender
        .try_send(Arc::new(ServerMessage::Pong), None)
        .expect("prefill must fit");
    let pending = match start_message_delivery_in_room(
        &metrics,
        Duration::from_secs(u64::MAX),
        &player_id,
        &handle,
        DeliveryMessage::new(Arc::new(ServerMessage::RoomLeft)),
        None,
    ) {
        DeliveryStart::Backpressured(pending) => pending,
        DeliveryStart::Complete(outcome) => {
            panic!("full queue unexpectedly completed with {outcome:?}")
        }
    };

    let task_metrics = Arc::clone(&metrics);
    let task =
        tokio::spawn(
            async move { finish_backpressured_delivery_in_room(&task_metrics, pending).await },
        );
    tokio::task::yield_now().await;
    assert!(
        !task.is_finished(),
        "deadline overflow must not expire a backpressured delivery immediately"
    );

    receiver.recv().await.expect("drain the queue prefill");
    let (_, _, outcome) = task.await.expect("delivery task must not panic");
    assert_eq!(outcome, DeliveryOutcome::Delivered);
    assert!(matches!(
        receiver.recv().await.as_deref(),
        Some(ServerMessage::RoomLeft)
    ));
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test(start_paused = true)]
async fn expired_backpressured_delivery_cannot_enqueue_after_capacity_returns() {
    let metrics = Arc::new(ServerMetrics::new());
    let player_id = PlayerId::from_u128(1);
    let (handle, mut receiver) = legacy_delivery_handle(1);
    handle
        .sender
        .try_send(Arc::new(ServerMessage::Pong), None)
        .expect("prefill must fit");
    let pending = match start_message_delivery_in_room(
        &metrics,
        Duration::from_secs(1),
        &player_id,
        &handle,
        DeliveryMessage::new(Arc::new(ServerMessage::Pong)),
        None,
    ) {
        DeliveryStart::Backpressured(pending) => pending,
        DeliveryStart::Complete(outcome) => {
            panic!("full queue unexpectedly completed with {outcome:?}")
        }
    };

    tokio::time::advance(Duration::from_millis(1_001)).await;
    let prefill = receiver
        .try_recv()
        .expect("capacity returns only after the deadline");
    assert!(matches!(prefill.as_ref(), ServerMessage::Pong));
    let (_, _, outcome) = finish_backpressured_delivery_in_room(&metrics, pending).await;

    assert_eq!(outcome, DeliveryOutcome::SlowConsumer);
    let late_delivery = receiver.try_recv();
    assert!(
        matches!(late_delivery, Err(mpsc::error::TryRecvError::Empty)),
        "an expired logical delivery must not use capacity returned after its deadline"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_enqueued
            .load(Ordering::Relaxed),
        0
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
    assert_eq!(
        metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        1
    );
}

#[tokio::test]
async fn production_limiters_export_exact_rejection_categories() {
    let config = super::ServerConfig {
        app_id_allowlist_enabled: true,
        rate_limit_config: crate::rate_limit::RateLimitConfig {
            max_room_creations: 0,
            max_join_attempts: 0,
            max_signals: 0,
            max_signal_errors: 0,
            max_inbound_error_replies: 0,
            time_window: Duration::from_secs(60),
            max_relay_bytes: 0,
            max_room_relay_bytes: 0,
        },
        ..super::ServerConfig::default()
    };
    let allowed_apps = vec![crate::config::AppRegistrationEntry {
        app_id: "limited".to_string(),
        app_name: "Limited".to_string(),
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute: Some(1),
        max_relay_bytes: None,
        require_connect_token: None,
    }];
    let server = super::EnhancedGameServer::new(
        config,
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        crate::database::DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        allowed_apps,
    )
    .await
    .expect("construct production server");

    assert!(server
        .app_id_allowlist
        .resolve_app_id(
            "limited",
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        )
        .await
        .is_ok());
    assert!(server
        .app_id_allowlist
        .resolve_app_id(
            "limited",
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        )
        .await
        .is_err());

    let player_id = Uuid::new_v4();
    assert!(server
        .rate_limiter
        .check_room_creation(&player_id)
        .await
        .is_err());
    assert!(server
        .rate_limiter
        .check_join_attempt(&player_id)
        .await
        .is_err());
    assert!(server.rate_limiter.check_signal(&player_id).await.is_err());
    assert!(server
        .rate_limiter
        .check_signal_error(&player_id)
        .await
        .is_err());

    let snapshot = server.metrics.snapshot().await;
    let rate_limits = &snapshot.rate_limiting;
    assert_eq!(rate_limits.rate_limit_rejections, 5);
    assert_eq!(rate_limits.auth_rejections, 1);
    assert_eq!(rate_limits.room_creation_rejections, 1);
    assert_eq!(rate_limits.join_attempt_rejections, 1);
    assert_eq!(rate_limits.signal_rejections, 1);
    assert_eq!(rate_limits.signal_error_rejections, 1);
    assert_eq!(
        rate_limits.rate_limit_rejections,
        rate_limits.auth_rejections
            + rate_limits.room_creation_rejections
            + rate_limits.join_attempt_rejections
            + rate_limits.signal_rejections
            + rate_limits.signal_error_rejections
    );

    let rendered = crate::websocket::prometheus::render_prometheus_metrics(
        &snapshot,
        &crate::server::OutboundQueueSample::default(),
        &crate::server::LiveStateSample::default(),
        &crate::websocket::SocketIoSample::default(),
        tokio::time::Instant::now(),
    );
    for expected in [
        "signal_fish_rate_limit_rejections_total 5",
        "signal_fish_rate_limit_auth_rejections_total 1",
        "signal_fish_rate_limit_room_creation_rejections_total 1",
        "signal_fish_rate_limit_join_attempt_rejections_total 1",
        "signal_fish_rate_limit_signal_rejections_total 1",
        "signal_fish_rate_limit_signal_error_rejections_total 1",
    ] {
        assert!(rendered.contains(expected), "missing {expected}");
    }
    for removed in [
        "signal_fish_rate_limit_resets_total",
        "signal_fish_rate_limit_minute_",
        "signal_fish_rate_limit_hour_",
        "signal_fish_rate_limit_day_",
    ] {
        assert!(!rendered.contains(removed), "stale series {removed}");
    }
}

/// Issue #552: an allowlist reload must prune the `app_relay_bytes`
/// series of revoked app IDs — a departed tenant must not keep surfacing
/// in the snapshot and Prometheus output for the life of the process —
/// while surviving series keep their counts, and a re-added app ID starts
/// fresh only when new traffic arrives.
#[tokio::test]
async fn allowlist_reload_prunes_revoked_app_relay_series() {
    fn app_entry(app_id: &str) -> crate::config::AppRegistrationEntry {
        crate::config::AppRegistrationEntry {
            app_id: app_id.to_string(),
            app_name: app_id.to_string(),
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: None,
            max_relay_bytes: None,
            require_connect_token: None,
        }
    }

    let config = super::ServerConfig {
        app_id_allowlist_enabled: true,
        ..super::ServerConfig::default()
    };
    let server = super::EnhancedGameServer::new(
        config,
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        crate::database::DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        vec![app_entry("kept-app"), app_entry("revoked-app")],
    )
    .await
    .expect("construct server with allowlist");

    let kept_id = crate::auth::middleware::deterministic_uuid("kept-app");
    let revoked_id = crate::auth::middleware::deterministic_uuid("revoked-app");
    server.metrics.record_app_relay_bytes(&kept_id, 500);
    server.metrics.record_app_relay_bytes(&revoked_id, 900);
    assert!(server
        .metrics
        .app_relay_bytes_snapshot()
        .contains_key(&revoked_id));

    let reload = server
        .reload_allowed_apps(vec![app_entry("kept-app")])
        .expect("reload applies");
    assert!(reload.applied);
    assert_eq!(reload.removed, vec!["revoked-app".to_string()]);

    let snapshot = server.metrics.app_relay_bytes_snapshot();
    assert!(
        !snapshot.contains_key(&revoked_id),
        "the revoked app's series must be pruned on reload"
    );
    assert_eq!(
        snapshot.get(&kept_id),
        Some(&500),
        "a surviving app's series must keep its counts"
    );

    // Prometheus output agrees with the snapshot.
    let rendered = crate::websocket::prometheus::render_prometheus_metrics(
        &server.metrics.snapshot().await,
        &crate::server::OutboundQueueSample::default(),
        &crate::server::LiveStateSample::default(),
        &crate::websocket::SocketIoSample::default(),
        tokio::time::Instant::now(),
    );
    assert!(
        !rendered.contains(&format!("app_id=\"{revoked_id}\"")),
        "the revoked app's Prometheus series must be gone"
    );
    assert!(
        rendered.contains(&format!("app_id=\"{kept_id}\"}} 500")),
        "the surviving app's Prometheus series must remain"
    );

    // Re-adding the same app ID must not resurrect old counts: the series
    // only exists once new traffic is recorded.
    server
        .reload_allowed_apps(vec![app_entry("kept-app"), app_entry("revoked-app")])
        .expect("reload applies");
    assert!(
        !server
            .metrics
            .app_relay_bytes_snapshot()
            .contains_key(&revoked_id),
        "re-adding a revoked app must start from no series"
    );
    server.metrics.record_app_relay_bytes(&revoked_id, 1);
    assert_eq!(
        server.metrics.app_relay_bytes_snapshot().get(&revoked_id),
        Some(&1),
        "new traffic after re-adding starts a fresh series"
    );
}

#[tokio::test]
async fn library_constructor_rejects_unjoinable_generated_room_codes() {
    let config = super::ServerConfig {
        room_code_prefix: Some("EU-".to_string()),
        ..super::ServerConfig::default()
    };
    let result = super::EnhancedGameServer::new(
        config,
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        crate::database::DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await;

    let error = match result {
        Ok(_) => panic!("invalid prefix must fail before server construction"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("server.room_code_prefix must contain only ASCII alphanumeric"),
        "constructor must report the exact invalid generation field: {error}"
    );
}

#[tokio::test]
async fn library_constructor_rejects_nonportable_outbound_limits() {
    for (invalid, expected) in [
        (0, "max_outbound_message_size must be greater than 0"),
        (
            crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE + 1,
            "max_outbound_message_size (67108865) must not exceed",
        ),
    ] {
        let config = super::ServerConfig {
            max_outbound_message_size: invalid,
            ..super::ServerConfig::default()
        };
        let result = super::EnhancedGameServer::new(
            config,
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            crate::database::DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await;

        let error = match result {
            Ok(_) => panic!("outbound limit {invalid} must fail before server construction"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains(expected),
            "constructor must report the invalid outbound limit: {error}"
        );
    }
}

#[tokio::test]
async fn library_constructor_rejects_inverted_message_caps() {
    let config = super::ServerConfig {
        max_message_size: 2_097_152,
        max_outbound_message_size: 1_048_576,
        ..super::ServerConfig::default()
    };
    let result = super::EnhancedGameServer::new(
        config,
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        crate::database::DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await;

    let error = match result {
        Ok(_) => panic!("inverted message caps must fail before server construction"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("max_message_size (2097152)")
            && error
                .to_string()
                .contains("max_outbound_message_size (1048576)"),
        "constructor must name the contradictory pairing: {error}"
    );
    assert!(
        error.to_string().contains("relay projection headroom"),
        "constructor must state the envelope-headroom requirement: {error}"
    );
}

/// Equality is part of the same failure class as inversion: the relayed
/// frame grows by the relay envelope, so a matching outbound cap admits
/// frames it cannot re-emit.
#[tokio::test]
async fn library_constructor_rejects_message_caps_without_relay_headroom() {
    let inbound = 1_048_576;
    let config = super::ServerConfig {
        max_message_size: inbound,
        max_outbound_message_size: inbound,
        ..super::ServerConfig::default()
    };
    let result = super::EnhancedGameServer::new(
        config,
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        crate::database::DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await;

    let error = match result {
        Ok(_) => panic!("caps without relay headroom must fail before server construction"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("relay projection headroom"),
        "constructor must state the envelope-headroom requirement: {error}"
    );
}

#[tokio::test]
async fn library_constructor_rejects_signal_cap_above_message_cap() {
    let config = super::ServerConfig {
        max_signal_bytes: 65_537,
        ..super::ServerConfig::default()
    };
    let result = super::EnhancedGameServer::new(
        config,
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        crate::database::DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await;

    let error = match result {
        Ok(_) => panic!("dead signal caps must fail before server construction"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("max_signal_bytes (65537) must not exceed security.max_message_size"),
        "constructor must name the dead signal cap: {error}"
    );
}
