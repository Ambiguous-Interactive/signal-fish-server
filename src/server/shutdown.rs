use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::coordination::CloseReason;
use crate::protocol::ServerMessage;
use tokio::time::Instant;

use super::EnhancedGameServer;

/// Both clocks are sampled once when the instance commits to drain.
pub(super) struct ShutdownDrainTiming {
    deadline_ms: u64,
    close_at: Instant,
}

/// Tracks an accepted upgrade until it fails or its socket supervisor returns.
pub(crate) struct SocketTaskGuard {
    server: Arc<EnhancedGameServer>,
}

impl SocketTaskGuard {
    pub(crate) fn server(&self) -> &Arc<EnhancedGameServer> {
        &self.server
    }
}

impl Drop for SocketTaskGuard {
    fn drop(&mut self) {
        if self
            .server
            .active_socket_tasks
            .fetch_sub(1, Ordering::AcqRel)
            == 1
        {
            self.server.active_socket_tasks_notify.notify_waiters();
        }
    }
}

/// Result of starting or observing the current shutdown drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownDrain {
    /// Unix epoch millisecond deadline advertised to v3 clients.
    pub deadline_ms: u64,
    /// The configured grace period before close code 4000.
    pub grace: Duration,
    /// Optional retry hint included in the v3 `GoingAway` advisory.
    pub retry_after_secs: Option<u64>,
    /// True only for the call that transitioned the server into draining.
    pub started_by_this_call: bool,
}

impl ShutdownDrain {
    /// How long the caller should wait before forcing shutdown closes.
    ///
    /// The first drain owner waits out the grace time it has not already spent
    /// announcing. Later observers use the already-advertised deadline instead
    /// of extending shutdown by another full grace window. A deadline only
    /// ever encodes "start + grace", so the observed wait is bounded by one
    /// grace period; the bound also keeps an overflowed `u64::MAX` sentinel
    /// deadline (or a backwards wall-clock step) from stretching the drain
    /// into a near-infinite sleep.
    ///
    /// Use [`run_drain_choreography`] to preserve the server's original
    /// monotonic deadline across callers and wall-clock adjustments.
    pub fn wait_before_close(self, elapsed_since_start: Duration) -> Duration {
        self.wait_before_close_since(elapsed_since_start, unix_epoch_ms_now())
    }

    fn wait_before_close_since(self, elapsed_since_start: Duration, now_ms: u64) -> Duration {
        if self.started_by_this_call {
            return self
                .grace
                .checked_sub(elapsed_since_start)
                .unwrap_or(Duration::ZERO);
        }

        Duration::from_millis(self.deadline_ms.saturating_sub(now_ms)).min(self.grace)
    }
}

impl EnhancedGameServer {
    /// Count the upgrade before the HTTP response can accept it. The drain
    /// uses the same gate, so it cannot observe zero and miss an acceptance.
    pub(crate) fn try_track_socket_upgrade(self: &Arc<Self>) -> Option<SocketTaskGuard> {
        let _commit_guard = self
            .shutdown_drain_commit_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (!self.is_draining()).then(|| self.track_socket_task())
    }

    /// Track a real WebSocket handler for bounded shutdown waiting.
    pub(crate) fn track_socket_task(self: &Arc<Self>) -> SocketTaskGuard {
        self.active_socket_tasks.fetch_add(1, Ordering::AcqRel);
        SocketTaskGuard {
            server: Arc::clone(self),
        }
    }

    /// Whether this server is already draining for shutdown.
    pub fn is_draining(&self) -> bool {
        self.shutdown_drain_timing.get().is_some()
    }

    /// Whether any accepted WebSocket upgrade or its handler is still active.
    ///
    /// A drain stops accepting upgrades, so zero means no WebSocket can
    /// still receive the shutdown close.
    pub fn has_active_socket_tasks(&self) -> bool {
        self.active_socket_tasks.load(Ordering::Acquire) > 0
    }

    /// Begin graceful shutdown drain, or return the already-advertised drain.
    ///
    /// The first caller fixes the deadline. Later callers observe the same
    /// deadline and do not re-announce a second drain window.
    pub fn begin_shutdown_drain(&self) -> ShutdownDrain {
        self.start_or_observe_shutdown_drain().0
    }

    fn start_or_observe_shutdown_drain(&self) -> (ShutdownDrain, Instant) {
        #[cfg(all(test, signal_fish_repository_tests))]
        self.signal_shutdown_drain_attempt_for_test();
        let _commit_guard = self
            .shutdown_drain_commit_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let grace = self.config.drain_grace;
        let started_by_this_call = self.shutdown_drain_timing.get().is_none();
        let timing = self.shutdown_drain_timing.get_or_init(|| {
            // The advisory represents time in u64 milliseconds. Limit
            // the local wait to that range and the platform clock range.
            let timer_grace = grace.min(Duration::from_millis(u64::MAX));
            ShutdownDrainTiming {
                close_at: crate::deadline::saturating_after(Instant::now(), timer_grace),
                deadline_ms: unix_deadline_ms_after(grace),
            }
        });
        if started_by_this_call {
            let _ = self.shutdown_drain_tx.send(true);
        }
        (
            ShutdownDrain {
                deadline_ms: timing.deadline_ms,
                grace,
                retry_after_secs: retry_after_secs(grace),
                started_by_this_call,
            },
            timing.close_at,
        )
    }

    pub(crate) fn shutdown_drain_receiver(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown_drain_tx.subscribe()
    }

    /// Best-effort v3 shutdown advisory fan-out.
    ///
    /// The close frame is the authoritative signal. `GoingAway` is advisory, so
    /// this never waits behind a full queue during shutdown.
    pub async fn announce_shutdown_drain(&self, drain: ShutdownDrain) -> usize {
        if !drain.started_by_this_call {
            tracing::debug!(
                deadline_ms = drain.deadline_ms,
                "Skipping duplicate shutdown GoingAway advisory for existing drain"
            );
            return 0;
        }

        let message = Arc::new(ServerMessage::GoingAway {
            deadline_ms: drain.deadline_ms,
            retry_after_secs: drain.retry_after_secs,
        });
        let mut enqueued = 0usize;
        for player_id in self.connection_manager.client_ids() {
            if !self.client_supports_v3(&player_id) {
                continue;
            }
            match self
                .message_coordinator
                .try_send_to_player(&player_id, Arc::clone(&message))
                .await
            {
                Ok(true) => enqueued = enqueued.saturating_add(1),
                Ok(false) => {
                    tracing::debug!(
                        %player_id,
                        "Shutdown GoingAway advisory was not queued"
                    );
                }
                Err(err) => {
                    tracing::debug!(
                        %player_id,
                        error = %err,
                        "Shutdown GoingAway advisory failed"
                    );
                }
            }
        }
        enqueued
    }

    /// Request shutdown close code 4000 on every active connection.
    pub fn close_connections_for_shutdown(&self) -> usize {
        let mut requested = 0usize;
        for player_id in self.connection_manager.client_ids() {
            if self
                .connection_manager
                .request_close_for(&player_id, CloseReason::Shutdown)
            {
                requested = requested.saturating_add(1);
            }
        }
        requested
    }

    /// Wait for accepted upgrades and socket handlers to finish during shutdown.
    ///
    /// The close frames are written by per-connection send tasks after
    /// [`Self::close_connections_for_shutdown`] requests `CloseReason::Shutdown`.
    /// Unregistration can happen before that bounded flush finishes, so this
    /// waits on the owned WebSocket supervisor lifetime instead of connection-map
    /// membership. It returns the number of handlers still active at timeout.
    pub async fn wait_for_shutdown_connections(&self, max_wait: Duration) -> usize {
        self.wait_for_shutdown_connections_until(
            crate::deadline::after(Instant::now(), max_wait),
            || {},
        )
        .await
    }

    async fn wait_for_shutdown_connections_until(
        &self,
        deadline: Option<Instant>,
        mut after_active_check: impl FnMut(),
    ) -> usize {
        loop {
            let notified = self.active_socket_tasks_notify.notified();
            tokio::pin!(notified);
            // Arm the waiter before reading the counter so the zero-task
            // transition cannot pass between the state check and the await.
            let _ = notified.as_mut().enable();

            let active_tasks = self.active_socket_tasks.load(Ordering::Acquire);
            if active_tasks == 0 {
                return 0;
            }

            let now = Instant::now();
            if deadline.is_some_and(|deadline| now >= deadline) {
                return active_tasks;
            }

            after_active_check();

            tokio::select! {
                () = &mut notified => {}
                _ = crate::deadline::wait_until(deadline) => {
                    return self.active_socket_tasks.load(Ordering::Acquire);
                }
            }
        }
    }
}

/// Everything the shutdown drain does after the shutdown signal arrives:
/// begin the drain, fan out the v3 `GoingAway` advisories, wait for grace or
/// for sockets to finish, force any remaining coded `4000` closes, and
/// settle the handlers before process exit.
///
/// Embedded servers that run their own accept loop call this after their
/// serve future returns, instead of reimplementing the choreography.
pub async fn run_drain_choreography(
    server: &EnhancedGameServer,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
) {
    let (drain, close_at) = server.start_or_observe_shutdown_drain();
    tracing::info!(
        deadline_ms = drain.deadline_ms,
        grace_ms = u64::try_from(drain.grace.as_millis()).unwrap_or(u64::MAX),
        started_by_this_call = drain.started_by_this_call,
        "Server shutdown drain started"
    );
    let going_away_sent = server.announce_shutdown_drain(drain).await;
    tracing::info!(
        going_away_sent,
        started_by_this_call = drain.started_by_this_call,
        "Shutdown GoingAway advisories enqueued"
    );

    let _ = shutdown_tx.send(true);

    server
        .wait_for_shutdown_connections_until(Some(close_at), || {})
        .await;

    let close_requests = server.close_connections_for_shutdown();
    tracing::info!(close_requests, "Shutdown close requests issued");

    let settle_timeout = crate::websocket::registered_connection_shutdown_settle_timeout();
    let remaining_connections = server.wait_for_shutdown_connections(settle_timeout).await;
    if remaining_connections > 0 {
        tracing::warn!(
            remaining_connections,
            settle_ms = u64::try_from(settle_timeout.as_millis()).unwrap_or(u64::MAX),
            "Shutdown drain ended with connections still registered"
        );
    }
}

fn retry_after_secs(grace: Duration) -> Option<u64> {
    (grace > Duration::ZERO).then_some(grace.as_secs().max(1))
}

fn unix_deadline_ms_after(grace: Duration) -> u64 {
    unix_deadline_ms_after_since(unix_epoch_duration_now(), grace)
}

fn unix_epoch_ms_now() -> u64 {
    u64::try_from(unix_epoch_duration_now().as_millis()).unwrap_or(u64::MAX)
}

fn unix_epoch_duration_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
}

fn unix_deadline_ms_after_since(now: Duration, grace: Duration) -> u64 {
    let deadline = now.saturating_add(grace);
    u64::try_from(deadline.as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "shutdown_tests.rs"]
mod tests;
