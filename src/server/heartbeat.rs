use crate::coordination::ConnectionCloseSignal;
use crate::database::GameDatabase;
use crate::metrics::ServerMetrics;
use crate::protocol::{PlayerId, RoomId, ServerMessage};
use dashmap::DashMap;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use super::connection_manager::ConnectionManager;
use super::{ClientLifecycle, EnhancedGameServer};

/// Captured activity-refresh dependencies for owned tasks that outlive the
/// borrowed server handle. Building it is cheap and allocation-free.
#[derive(Clone)]
pub(super) struct ActivityRefresh {
    connection_manager: Arc<ConnectionManager>,
    database: Arc<dyn GameDatabase>,
    metrics: Arc<ServerMetrics>,
    spectator_rooms: Arc<DashMap<PlayerId, RoomId>>,
    heartbeat_throttle: StdDuration,
}

impl ActivityRefresh {
    /// Refresh liveness only while the source remains open. Callers hold the
    /// source lifecycle gate so identity and close stay pinned.
    pub(super) async fn refresh_while_open(
        &self,
        player_id: &PlayerId,
        source_close: Option<&ConnectionCloseSignal>,
    ) -> bool {
        let refresh = async {
            self.connection_manager.record_ping(player_id);
            maybe_update_last_seen_with(
                &self.connection_manager,
                &*self.database,
                &self.metrics,
                &self.spectator_rooms,
                self.heartbeat_throttle,
                player_id,
            )
            .await;
        };
        match source_close {
            Some(close) => close.while_open(refresh).await.is_some(),
            None => {
                refresh.await;
                true
            }
        }
    }
}

async fn maybe_update_last_seen_with(
    connection_manager: &ConnectionManager,
    database: &dyn GameDatabase,
    metrics: &ServerMetrics,
    spectator_rooms: &DashMap<PlayerId, RoomId>,
    heartbeat_throttle: StdDuration,
    player_id: &PlayerId,
) {
    let reservation = connection_manager.reserve_last_seen_update(player_id, heartbeat_throttle);

    if let Some(reservation) = reservation {
        metrics.increment_heartbeat_updates();
        let player_updated = match database.update_player_last_seen(player_id).await {
            Err(e) => {
                tracing::warn!(%player_id, "Failed to update player last_seen: {}", e);
                false
            }
            Ok(()) => true,
        };
        let occupied_room = connection_manager
            .get_client_room(player_id)
            .or_else(|| spectator_rooms.get(player_id).map(|entry| *entry.value()));
        let room_updated = if let Some(room_id) = occupied_room {
            match database.update_room_activity(&room_id).await {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(%player_id, %room_id, "Failed to update room activity: {}", e);
                    false
                }
            }
        } else {
            true
        };
        if player_updated && room_updated {
            reservation.complete();
        }
    } else {
        metrics.increment_heartbeat_skipped();
        tracing::trace!(%player_id, "Skipped last_seen update (throttled)");
    }
}

impl EnhancedGameServer {
    pub(crate) async fn record_transport_activity_from_lifecycle(
        &self,
        player_id: &PlayerId,
        source_lifecycle: Arc<ClientLifecycle>,
    ) {
        let Some(close) = self
            .connection_manager
            .close_signal_for_lifecycle(player_id, &source_lifecycle)
        else {
            return;
        };
        self.refresh_socket_activity(player_id, &source_lifecycle, &close)
            .await;
    }

    /// Keep activity on the physical socket's lifecycle. Close can release
    /// this wait before dispatch, including while activity storage is pending.
    pub(super) async fn refresh_socket_activity(
        &self,
        player_id: &PlayerId,
        lifecycle: &Arc<ClientLifecycle>,
        close: &ConnectionCloseSignal,
    ) -> bool {
        close
            .while_open(async {
                let _guard = lifecycle.lock().await;
                if lifecycle.player_id() != *player_id
                    || !self
                        .connection_manager
                        .lifecycle_matches(player_id, lifecycle)
                {
                    return false;
                }
                self.refresh_client_activity(player_id).await;
                true
            })
            .await
            .unwrap_or(false)
    }

    /// Refresh liveness without sending an application-level Pong.
    pub(super) async fn refresh_client_activity(&self, player_id: &PlayerId) {
        self.record_client_activity(player_id);
        self.maybe_update_last_seen(player_id).await;
    }

    /// Refresh activity for an accepted frame whose source lifecycle gate is
    /// already held. No second lock is taken. Close still aborts the refresh.
    pub(super) async fn refresh_client_activity_while_open(
        &self,
        player_id: &PlayerId,
        source_close: Option<&ConnectionCloseSignal>,
    ) -> bool {
        match source_close {
            Some(close) => close
                .while_open(self.refresh_client_activity(player_id))
                .await
                .is_some(),
            None => {
                self.refresh_client_activity(player_id).await;
                true
            }
        }
    }

    /// Capture the activity-refresh dependencies for an owned task.
    pub(super) fn activity_refresh(&self) -> ActivityRefresh {
        ActivityRefresh {
            connection_manager: Arc::clone(&self.connection_manager),
            database: Arc::clone(&self.database),
            metrics: Arc::clone(&self.metrics),
            spectator_rooms: Arc::clone(&self.spectator_service.spectator_rooms),
            heartbeat_throttle: self.config.heartbeat_throttle,
        }
    }

    /// Handle ping with coordination.
    ///
    /// Close can interrupt a pending source or reply route wait.
    /// An admitted reply retains source ordering if its caller is canceled.
    /// A live Ping records the in-memory timestamp for disconnect detection and
    /// replies `Pong`. The throttled `last_seen` + room-activity refresh is done
    /// once per routed Ping frame under the source lifecycle gate (#2177).
    ///
    /// The `Pong` reply charges the per-connection error-reply budget
    /// (issue #518): a Ping flood is the same one-write-one-reply
    /// amplification channel as malformed-frame refusals. An exhausted budget
    /// closes the connection with `4006 inbound_rate_limited` instead of
    /// answering again; the valid frame still refreshes liveness before the
    /// charge, and the close itself follows.
    pub async fn handle_ping(&self, player_id: &PlayerId) {
        self.handle_ping_from_lifecycle(player_id, None).await;
    }

    pub(super) async fn handle_ping_from_lifecycle(
        &self,
        player_id: &PlayerId,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
        let routed = source_lifecycle.is_some();
        let Some(lifecycle) =
            source_lifecycle.or_else(|| self.connection_manager.client_lifecycle(player_id))
        else {
            return;
        };
        let Some(close) = self
            .connection_manager
            .close_signal_for_lifecycle(player_id, &lifecycle)
        else {
            return;
        };
        let Some(lifecycle_guard) = close.while_open(Arc::clone(&lifecycle).lock_owned()).await
        else {
            return;
        };
        if lifecycle.player_id() != *player_id
            || !self
                .connection_manager
                .lifecycle_matches(player_id, &lifecycle)
        {
            return;
        }
        // A valid Ping is accepted activity even when its Pong reply budget is
        // exhausted, so it refreshes liveness like every accepted text frame.
        if routed
            && !self
                .refresh_client_activity_while_open(player_id, Some(&close))
                .await
        {
            return;
        }

        let connection_manager = Arc::clone(&self.connection_manager);
        let message_coordinator = Arc::clone(&self.message_coordinator);
        let player_id = *player_id;
        let completion = tokio::spawn(async move {
            let _lifecycle_guard = lifecycle_guard;
            if close.requested_reason().is_some() {
                return;
            }
            connection_manager.record_ping(&player_id);
            if !connection_manager.charge_error_reply(&player_id).await {
                return;
            }
            let _ = message_coordinator
                .send_to_player_on_socket(&player_id, &close, Arc::new(ServerMessage::Pong))
                .await;
        });
        if let Err(error) = completion.await {
            tracing::error!(%player_id, %error, "Ping response transaction failed");
        }
    }

    /// Conditionally updates `last_seen` if the throttle threshold has elapsed.
    /// This reduces database writes while keeping local liveness timestamps current.
    /// A canceled or failed refresh permits the next message to retry.
    pub(super) async fn maybe_update_last_seen(&self, player_id: &PlayerId) {
        maybe_update_last_seen_with(
            &self.connection_manager,
            &*self.database,
            &self.metrics,
            &self.spectator_service.spectator_rooms,
            self.config.heartbeat_throttle,
            player_id,
        )
        .await;
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "heartbeat_tests.rs"]
mod tests;
