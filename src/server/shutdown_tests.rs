use super::super::{NegotiatedProtocol, ServerConfig};
use super::*;
use crate::config::{
    CoordinationConfig, MetricsConfig, ProtocolConfig, RelayTypeConfig, SessionConfig,
    TransportSecurityConfig, TurnConfig,
};
use crate::coordination::ConnectionCloseSignal;
use crate::database::DatabaseConfig;
use crate::protocol::{Topology, Transport};
use tokio::sync::mpsc::error::TryRecvError;

async fn test_server_with_grace(grace: Duration) -> Arc<EnhancedGameServer> {
    EnhancedGameServer::new(
        ServerConfig {
            drain_grace: grace,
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
    .expect("construct server")
}

#[test]
fn unix_deadline_ms_after_never_returns_drain_sentinel() {
    assert_eq!(
        unix_deadline_ms_after_since(Duration::ZERO, Duration::ZERO),
        1
    );
    assert_eq!(
        unix_deadline_ms_after_since(Duration::from_millis(41), Duration::from_millis(1)),
        42
    );
}

#[test]
fn first_shutdown_drain_waits_only_unelapsed_grace() {
    let drain = ShutdownDrain {
        deadline_ms: 1_000,
        grace: Duration::from_secs(30),
        retry_after_secs: Some(30),
        started_by_this_call: true,
    };

    assert_eq!(
        drain.wait_before_close_since(Duration::from_secs(2), 0),
        Duration::from_secs(28)
    );
    assert_eq!(
        drain.wait_before_close_since(Duration::from_secs(31), 0),
        Duration::ZERO
    );
}

#[test]
fn observed_shutdown_drain_waits_until_existing_deadline() {
    let drain = ShutdownDrain {
        deadline_ms: 1_100,
        grace: Duration::from_secs(30),
        retry_after_secs: Some(30),
        started_by_this_call: false,
    };

    assert_eq!(
        drain.wait_before_close_since(Duration::from_secs(2), 1_000),
        Duration::from_millis(100)
    );
    assert_eq!(
        drain.wait_before_close_since(Duration::ZERO, 1_100),
        Duration::ZERO
    );
    assert_eq!(
        drain.wait_before_close_since(Duration::ZERO, 1_200),
        Duration::ZERO
    );
}

/// An observer of a drain whose stored deadline overflowed to the
/// `u64::MAX` sentinel must not sleep ~u64::MAX milliseconds before
/// forcing the coded closes: the observed wait is bounded by the grace
/// window the first drain owner announced, the same bound a normal
/// deadline always satisfies.
#[test]
fn observed_shutdown_drain_sentinel_deadline_is_bounded_by_grace() {
    let drain = ShutdownDrain {
        deadline_ms: u64::MAX,
        grace: Duration::from_secs(30),
        retry_after_secs: Some(30),
        started_by_this_call: false,
    };

    assert_eq!(
        drain.wait_before_close_since(Duration::ZERO, 0),
        Duration::from_secs(30),
        "a sentinel deadline must not extend the drain past one grace window"
    );
}

#[tokio::test]
async fn observed_shutdown_drain_does_not_reannounce_goingaway() {
    let server = EnhancedGameServer::new(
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
    .expect("failed to construct test server");
    let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
    let player_id = server
        .register_client(sender, "127.0.0.1:48990".parse().unwrap())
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

    let first_drain = server.begin_shutdown_drain();
    assert!(first_drain.started_by_this_call);
    assert_eq!(server.announce_shutdown_drain(first_drain).await, 1);
    let first_message = receiver
        .recv()
        .await
        .expect("first drain should enqueue GoingAway");
    assert!(matches!(
        &*first_message,
        ServerMessage::GoingAway { deadline_ms, .. } if *deadline_ms == first_drain.deadline_ms
    ));

    let observed_drain = server.begin_shutdown_drain();
    assert!(!observed_drain.started_by_this_call);
    assert_eq!(
        observed_drain.deadline_ms, first_drain.deadline_ms,
        "later callers must observe the original advertised deadline"
    );
    assert_eq!(
        server.announce_shutdown_drain(observed_drain).await,
        0,
        "observed drains must not send a duplicate advisory"
    );
    let duplicate_advisory = receiver.try_recv();
    assert!(
        matches!(duplicate_advisory, Err(TryRecvError::Empty)),
        "duplicate drain should not enqueue another GoingAway"
    );
}

#[tokio::test]
async fn active_socket_task_tracking_reflects_live_handlers() {
    let server = EnhancedGameServer::new(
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
    .expect("failed to construct test server");

    assert!(
        !server.has_active_socket_tasks(),
        "a freshly constructed server has no live socket handlers"
    );
    let guard = server.track_socket_task();
    assert!(
        server.has_active_socket_tasks(),
        "a tracked handler must be reported as live for the drain grace skip"
    );
    drop(guard);
    assert!(
        !server.has_active_socket_tasks(),
        "a returned handler must stop counting toward the drain grace skip"
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_keeps_the_original_grace_for_a_live_handler() {
    let grace = Duration::from_millis(300);
    let server = EnhancedGameServer::new(
        ServerConfig {
            drain_grace: grace,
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

    let (sender, _receiver) = tokio::sync::mpsc::channel(4);
    let (close, mut listener) = ConnectionCloseSignal::channel();
    server
        .register_client_with_close(sender, close, "127.0.0.1:48990".parse().unwrap())
        .await
        .expect("client registration succeeds");
    let guard = server.try_track_socket_upgrade().expect("accept upgrade");
    let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
    let started = tokio::time::Instant::now();
    let choreography = {
        let server = std::sync::Arc::clone(&server);
        tokio::spawn(async move {
            run_drain_choreography(&server, shutdown_tx).await;
        })
    };

    let close_reason = tokio::time::timeout(Duration::from_secs(1), listener.closed())
        .await
        .expect("drain requests a shutdown close");
    assert_eq!(close_reason, Some(CloseReason::Shutdown));
    let elapsed = started.elapsed();
    assert!(elapsed >= grace, "handler gets the advertised grace");
    assert!(
        elapsed <= grace + Duration::from_millis(5),
        "the drain must use the original grace, got {elapsed:?}"
    );
    drop(guard);

    choreography
        .await
        .expect("choreography task must not panic");
}

#[tokio::test(start_paused = true)]
async fn observed_shutdown_drain_uses_the_first_monotonic_deadline() {
    let grace = Duration::from_secs(30);
    let server = test_server_with_grace(grace).await;
    let (sender, _receiver) = tokio::sync::mpsc::channel(4);
    let (close, mut listener) = ConnectionCloseSignal::channel();
    server
        .register_client_with_close(sender, close, "127.0.0.1:48991".parse().unwrap())
        .await
        .expect("register client");
    let guard = server.try_track_socket_upgrade().expect("accept upgrade");
    let started = tokio::time::Instant::now();
    assert!(server.begin_shutdown_drain().started_by_this_call);
    tokio::time::advance(Duration::from_secs(20)).await;

    let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
    let choreography = {
        let server = Arc::clone(&server);
        tokio::spawn(async move { run_drain_choreography(&server, shutdown_tx).await })
    };
    let early = started + grace - Duration::from_millis(10);
    assert!(tokio::time::timeout_at(early, listener.closed())
        .await
        .is_err());
    let close_reason = tokio::time::timeout_at(
        started + grace + Duration::from_millis(5),
        listener.closed(),
    )
    .await
    .expect("the later caller must close at the first drain's deadline");
    assert_eq!(close_reason, Some(CloseReason::Shutdown));
    drop(guard);
    choreography.await.expect("choreography finishes");
}

#[tokio::test(start_paused = true)]
async fn oversized_shutdown_grace_has_a_finite_shared_deadline() {
    let server = test_server_with_grace(Duration::MAX).await;
    let started = Instant::now();
    let (first, close_at) = server.start_or_observe_shutdown_drain();
    let expected = crate::deadline::saturating_after(started, Duration::from_millis(u64::MAX));
    assert_eq!(close_at, expected, "oversized grace gets a finite deadline");
    assert_eq!(first.deadline_ms, u64::MAX);

    tokio::time::advance(Duration::from_secs(1)).await;
    let (observed, observed_close_at) = server.start_or_observe_shutdown_drain();
    assert_eq!(observed_close_at, close_at);
    assert_eq!(observed.deadline_ms, first.deadline_ms);
}

#[tokio::test(start_paused = true)]
async fn shutdown_grace_ends_when_the_last_socket_task_finishes() {
    let server = EnhancedGameServer::new(
        ServerConfig {
            drain_grace: Duration::from_secs(30),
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
    let first = server
        .try_track_socket_upgrade()
        .expect("accept first upgrade");
    let last = server
        .try_track_socket_upgrade()
        .expect("accept second upgrade");
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let drain = {
        let server = Arc::clone(&server);
        tokio::spawn(async move { run_drain_choreography(&server, shutdown_tx).await })
    };
    shutdown_rx
        .wait_for(|started| *started)
        .await
        .expect("drain starts while both sockets are live");
    assert!(server.try_track_socket_upgrade().is_none());

    drop(first);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!drain.is_finished(), "the remaining socket still has grace");

    drop(last);
    tokio::time::timeout(Duration::from_millis(10), drain)
        .await
        .expect("a drain with no live sockets must finish before grace expires")
        .expect("drain task must not panic");
}

#[tokio::test(start_paused = true)]
async fn shutdown_connection_wait_does_not_miss_zero_transition_after_count_check() {
    let server = EnhancedGameServer::new(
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
    .expect("failed to construct test server");
    let mut guard = Some(server.track_socket_task());

    let remaining = tokio::select! {
        remaining = server.wait_for_shutdown_connections_until(
            Some(Instant::now() + Duration::from_secs(30)),
            || {
                drop(guard.take());
            },
        ) => remaining,
        () = tokio::time::sleep(Duration::from_millis(1)) => {
            panic!("shutdown wait missed the zero-active notification");
        }
    };

    assert_eq!(remaining, 0);
}

#[tokio::test(start_paused = true)]
async fn unrepresentable_shutdown_wait_does_not_expire_immediately() {
    let server = EnhancedGameServer::new(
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
    .expect("failed to construct test server");
    let mut guard = Some(server.track_socket_task());

    let deadline = crate::deadline::after(Instant::now(), Duration::from_secs(u64::MAX));
    let remaining = server
        .wait_for_shutdown_connections_until(deadline, || drop(guard.take()))
        .await;

    assert_eq!(
        remaining, 0,
        "deadline overflow must still allow the active socket to settle"
    );
}
