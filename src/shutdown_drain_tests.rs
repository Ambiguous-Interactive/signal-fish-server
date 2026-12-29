use super::{finish_background_shutdown, post_drain_settle_bound, serve_with_post_drain_bound};
use signal_fish_server::config::{
    CoordinationConfig, MetricsConfig, ProtocolConfig, RelayTypeConfig, SessionConfig,
    TransportSecurityConfig, TurnConfig,
};
use signal_fish_server::database::DatabaseConfig;
use signal_fish_server::server::{run_drain_choreography, EnhancedGameServer, ServerConfig};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::watch;

async fn test_server_with_grace(grace: std::time::Duration) -> Arc<EnhancedGameServer> {
    let server_config = ServerConfig {
        drain_grace: grace,
        ..ServerConfig::default()
    };
    EnhancedGameServer::new(
        server_config,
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

/// Regression pin: once `begin_shutdown_drain` has committed the server to
/// draining, `finish_background_shutdown` must join the drain task even if
/// the process watch has not been flipped yet. The choreography only sends
/// the watch after the GoingAway fan-out; a watch-based guard aborts the
/// committed drain when the serve future returns inside that window, and
/// every connected client is dropped with no close frame at all.
#[tokio::test(start_paused = true)]
async fn finish_background_shutdown_joins_a_begun_drain_before_the_watch_flips() {
    let server = test_server_with_grace(std::time::Duration::from_secs(10)).await;
    server.begin_shutdown_drain();

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let choreography_ran = Arc::new(AtomicBool::new(false));
    let drain_task = {
        let server = Arc::clone(&server);
        let choreography_ran = Arc::clone(&choreography_ran);
        let shutdown_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            run_drain_choreography(&server, shutdown_tx).await;
            choreography_ran.store(true, Ordering::Release);
        })
    };
    let cleanup_task = tokio::spawn(async {});

    finish_background_shutdown(&server, shutdown_tx, drain_task, cleanup_task)
        .await
        .expect("a joined, healthy drain finish must succeed");

    assert!(
        choreography_ran.load(Ordering::Acquire),
        "a begun drain must be joined to completion, not aborted: aborting drops \
         every client's GoingAway advisory and coded 4000 close frame"
    );
    assert!(
        *shutdown_rx.borrow(),
        "the joined choreography must still flip the process watch for other watchers"
    );
}

/// The inverse contract: with no drain begun, the drain task is parked in
/// the signal wait and could never complete, so it must be aborted to let
/// a spontaneous serve-loop failure exit instead of hanging the process.
/// A regression to joining unconditionally fails the timeout below, which
/// is the only alternative to aborting in `finish_background_shutdown`.
#[tokio::test(start_paused = true)]
async fn finish_background_shutdown_aborts_the_parked_task_when_no_drain_begun() {
    let server = test_server_with_grace(std::time::Duration::from_secs(10)).await;
    let (shutdown_tx, _shutdown_rx) = watch::channel(false);

    let drain_task = tokio::spawn(async {
        // Stands in for the real drain task parked in the signal wait.
        std::future::pending::<()>().await;
    });
    let cleanup_task = tokio::spawn(async {});

    let finished = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        finish_background_shutdown(&server, shutdown_tx, drain_task, cleanup_task),
    )
    .await;

    assert!(
        finished.is_ok(),
        "shutdown finish must abort a drain task that never began draining instead \
         of blocking process exit on the parked signal wait"
    );
    assert!(
        finished.expect("timeout guard").is_ok(),
        "a healthy abort-path finish must not report an error"
    );
}

/// A drain task that panics mid-choreography is not a clean shutdown:
/// clients may have been dropped without their coded close frames and
/// background work skipped, so the JoinError must surface as an error
/// instead of being swallowed into an `Ok(())` exit.
#[tokio::test(start_paused = true)]
async fn finish_background_shutdown_surfaces_a_panicked_drain_task() {
    let server = test_server_with_grace(std::time::Duration::from_secs(10)).await;
    server.begin_shutdown_drain();

    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    let drain_task = tokio::spawn(async {
        panic!("synthetic drain panic");
    });
    let cleanup_task = tokio::spawn(async {});

    let result = finish_background_shutdown(&server, shutdown_tx, drain_task, cleanup_task).await;

    assert!(
        result.is_err(),
        "a panicked drain task must not report a clean shutdown"
    );
}

/// The inverse seat: a cleanup-task panic means the process ran with its
/// reaper dead, so the finish must surface the failure rather than exit 0
/// (parity with the library supervisor's cleanup-task propagation).
#[tokio::test(start_paused = true)]
async fn finish_background_shutdown_surfaces_a_panicked_cleanup_task() {
    let server = test_server_with_grace(std::time::Duration::from_secs(10)).await;
    let (shutdown_tx, _shutdown_rx) = watch::channel(false);

    let drain_task = tokio::spawn(async {
        // Stands in for the real drain task parked in the signal wait.
        std::future::pending::<()>().await;
    });
    let cleanup_task = tokio::spawn(async {
        panic!("synthetic cleanup panic");
    });

    let result = finish_background_shutdown(&server, shutdown_tx, drain_task, cleanup_task).await;

    assert!(
        result.is_err(),
        "a panicked cleanup task must not report a clean exit"
    );
}

/// Regression pin for the mid-drain forced exit: the choreography flips
/// the PROCESS watch *before* its grace wait and coded closes
/// (shutdown.rs sends at the top of the choreography), so the bound must
/// ignore that flip entirely and anchor on choreography completion.
#[tokio::test(start_paused = true)]
async fn post_drain_settle_bound_ignores_the_process_watch_and_waits_for_choreography_completion() {
    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    let (drain_done_tx, drain_done_rx) = watch::channel(false);
    let settle = std::time::Duration::from_secs(5);

    let bound = tokio::spawn(post_drain_settle_bound(drain_done_rx, settle));
    tokio::task::yield_now().await;

    shutdown_tx
        .send(true)
        .expect("process watch receiver is held");
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(60)).await;
    assert!(
        !bound.is_finished(),
        "a process-watch flip (which happens mid-drain) must not fire the bound: \
         firing there force-exits healthy drains during the grace wait"
    );

    drain_done_tx
        .send(true)
        .expect("bound task still holds the receiver");
    tokio::task::yield_now().await;
    tokio::time::advance(settle).await;
    bound
        .await
        .expect("the bound fires after choreography completion and the settle");
}

/// A panicked drain task drops its sender without signaling: the bound
/// must still fire after one settle, so a stalled client cannot hang the
/// process behind a choreography that will never complete.
#[tokio::test(start_paused = true)]
async fn post_drain_settle_bound_fires_when_the_drain_task_dies_without_signaling() {
    let (drain_done_tx, drain_done_rx) = watch::channel(false);
    let settle = std::time::Duration::from_secs(5);

    let bound = tokio::spawn(post_drain_settle_bound(drain_done_rx, settle));
    tokio::task::yield_now().await;
    drop(drain_done_tx);
    tokio::task::yield_now().await;

    tokio::time::advance(settle).await;
    bound
        .await
        .expect("sender drop releases the bound after the settle");
}

#[tokio::test(start_paused = true)]
async fn bounded_serve_returns_the_result_when_the_serve_future_completes_first() {
    let (_drain_done_tx, drain_done_rx) = watch::channel(false);

    let result = serve_with_post_drain_bound(
        std::future::ready(Ok(())),
        drain_done_rx,
        std::time::Duration::from_secs(10),
    )
    .await;

    assert_eq!(
        result
            .expect("a completing serve future must yield its result")
            .expect("serve must succeed"),
        (),
        "a serve future that finishes inside the budget must pass through unchanged"
    );
}

/// The core regression pin for the unbounded-serve hang: a client parked
/// mid-HTTP-request keeps hyper's connection task alive forever, so the
/// serve future never returns even though the drain completed. The bound
/// must convert that hang into a forced exit after one settle budget.
#[tokio::test(start_paused = true)]
async fn bounded_serve_forces_exit_when_the_listener_never_settles() {
    let (drain_done_tx, drain_done_rx) = watch::channel(false);
    let settle = std::time::Duration::from_secs(30);

    let bounded = tokio::spawn(serve_with_post_drain_bound(
        std::future::pending::<std::io::Result<()>>(),
        drain_done_rx,
        settle,
    ));
    tokio::task::yield_now().await;

    drain_done_tx
        .send(true)
        .expect("bounded serve still holds the receiver");
    tokio::task::yield_now().await;
    tokio::time::advance(settle).await;

    let result = bounded
        .await
        .expect("the bounded serve returns after the bound fires");
    assert!(
        result.is_none(),
        "a serve future that outlives the post-drain settle budget must be reported \
         as a forced exit, not awaited forever"
    );
}

/// With no live socket handler nothing can ever receive the coded `4000`
/// close, so the idle drain must not wait out the grace window before
/// exiting: that delay is pure restart time against the operator's
/// termination budget.
#[tokio::test]
async fn idle_shutdown_drain_does_not_wait_out_the_grace() {
    let grace = std::time::Duration::from_millis(300);
    let server = test_server_with_grace(grace).await;
    assert!(!server.has_active_socket_tasks());

    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    let started = std::time::Instant::now();
    run_drain_choreography(&server, shutdown_tx).await;

    assert!(
        started.elapsed() < grace,
        "an idle drain must skip the grace wait: no handler remains to receive \
         the shutdown close frames"
    );
}
