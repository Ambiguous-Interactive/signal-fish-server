use super::{ClientLifecycle, EnhancedGameServer};
use crate::coordination::ConnectionCloseSignal;
use crate::protocol::{ErrorCode, PlayerId, ServerMessage};
use std::sync::Arc;

pub(super) async fn send_error_to_player(
    connection_manager: &super::connection_manager::ConnectionManager,
    message_coordinator: &dyn crate::coordination::MessageCoordinator,
    player_id: &PlayerId,
    message: String,
    error_code: Option<ErrorCode>,
) -> anyhow::Result<()> {
    if !connection_manager.charge_error_reply(player_id).await {
        return Ok(());
    }
    message_coordinator
        .send_to_player(
            player_id,
            Arc::new(ServerMessage::Error {
                message,
                error_code,
            }),
        )
        .await
}

/// Send a refusal while the caller holds the physical source's lifecycle.
pub(super) async fn send_error_to_player_on_socket(
    connections: &super::connection_manager::ConnectionManager,
    coordinator: &dyn crate::coordination::MessageCoordinator,
    player_id: &PlayerId,
    close: &ConnectionCloseSignal,
    message: String,
    error_code: ErrorCode,
) -> anyhow::Result<()> {
    if close.requested_reason().is_some() || !connections.charge_error_reply(player_id).await {
        return Ok(());
    }
    coordinator
        .send_to_player_on_socket(
            player_id,
            close,
            Arc::new(ServerMessage::Error {
                message,
                error_code: Some(error_code),
            }),
        )
        .await
}

impl EnhancedGameServer {
    pub(super) async fn send_error_to_player_on_socket(
        &self,
        player_id: &PlayerId,
        close: &ConnectionCloseSignal,
        message: String,
        error_code: ErrorCode,
    ) {
        let _ = send_error_to_player_on_socket(
            self.connection_manager.as_ref(),
            self.message_coordinator.as_ref(),
            player_id,
            close,
            message,
            error_code,
        )
        .await;
    }

    pub(super) async fn send_error_to_player_for_source(
        &self,
        player_id: &PlayerId,
        message: String,
        error_code: Option<ErrorCode>,
        source_lifecycle: Option<&Arc<ClientLifecycle>>,
    ) -> anyhow::Result<()> {
        match source_lifecycle {
            Some(lifecycle) => {
                self.send_error_to_player_from_lifecycle(
                    player_id,
                    message,
                    error_code,
                    Arc::clone(lifecycle),
                )
                .await
            }
            None => {
                self.send_error_to_player(player_id, message, error_code)
                    .await
            }
        }
    }

    /// Send a socket-originated refusal only while that socket owns the ID.
    pub(crate) async fn send_error_to_player_from_lifecycle(
        &self,
        player_id: &PlayerId,
        message: String,
        error_code: Option<ErrorCode>,
        source_lifecycle: Arc<ClientLifecycle>,
    ) -> anyhow::Result<()> {
        let Some(close) = self
            .connection_manager
            .close_signal_for_lifecycle(player_id, &source_lifecycle)
        else {
            return Ok(());
        };
        let Some(guard) = close
            .while_open(Arc::clone(&source_lifecycle).lock_owned())
            .await
        else {
            return Ok(());
        };
        if source_lifecycle.player_id() != *player_id
            || !self
                .connection_manager
                .lifecycle_matches(player_id, &source_lifecycle)
        {
            return Ok(());
        }
        self.send_ordered_socket_refusal(
            *player_id,
            close,
            guard,
            ServerMessage::Error {
                message,
                error_code,
            },
            true,
        )
        .await
    }

    /// Retain source order after caller cancellation. Socket close releases
    /// the lifecycle while delivery that already started finishes accounting.
    pub(super) async fn send_ordered_socket_refusal(
        &self,
        player_id: PlayerId,
        close: ConnectionCloseSignal,
        guard: tokio::sync::OwnedMutexGuard<()>,
        message: ServerMessage,
        await_pending_after_close: bool,
    ) -> anyhow::Result<()> {
        let connections = Arc::clone(&self.connection_manager);
        let coordinator = Arc::clone(&self.message_coordinator);
        let mut close_listener = close.subscribe();
        let completion = tokio::spawn(async move {
            if close
                .while_open(connections.charge_error_reply(&player_id))
                .await
                != Some(true)
            {
                return Ok(());
            }
            let delivery =
                coordinator.send_to_player_on_socket(&player_id, &close, Arc::new(message));
            tokio::pin!(delivery);
            match close.while_open(&mut delivery).await {
                Some(result) => result,
                None => {
                    // The coordinator cancels pending route lookup on close.
                    // A delivery past that boundary still owns its outcome.
                    drop(guard);
                    if await_pending_after_close {
                        if let Err(error) = delivery.await {
                            tracing::error!(%player_id, %error, "Source refusal delivery failed during close");
                        }
                    }
                    Ok(())
                }
            }
        });
        tokio::select! {
            biased;
            result = completion => result.map_err(|error| anyhow::anyhow!("Source refusal transaction failed: {error}"))?,
            _ = close_listener.closed() => Ok(()),
        }
    }

    /// Send one charged refusal in source order, releasing on close.
    pub(super) async fn send_refusal_to_source(
        &self,
        player_id: &PlayerId,
        source_close: Option<&ConnectionCloseSignal>,
        lifecycle_guard: &mut Option<tokio::sync::OwnedMutexGuard<()>>,
        message: ServerMessage,
    ) -> anyhow::Result<()> {
        if let Some(close) = source_close {
            let Some(guard) = lifecycle_guard.take() else {
                return Ok(());
            };
            return self
                .send_source_refusal(*player_id, close.clone(), guard, message)
                .await;
        }
        if !self.connection_manager.charge_error_reply(player_id).await {
            return Ok(());
        }
        self.message_coordinator
            .send_to_player(player_id, Arc::new(message))
            .await
    }

    /// Retain source order while close releases the lifecycle and cancels a
    /// pending queued refusal. A started coordinator delivery still finishes.
    async fn send_source_refusal(
        &self,
        player_id: PlayerId,
        close: ConnectionCloseSignal,
        guard: tokio::sync::OwnedMutexGuard<()>,
        message: ServerMessage,
    ) -> anyhow::Result<()> {
        send_source_refusal_on_socket(
            Arc::clone(&self.connection_manager),
            Arc::clone(&self.message_coordinator),
            player_id,
            close,
            guard,
            message,
        )
        .await
    }

    /// Charge one polite per-frame reply against the player's per-connection
    /// error-reply budget (issue #518). Returns `false` when the budget is
    /// exhausted: the caller must NOT send the reply — the budget's own
    /// farewell has been sent and the `4006 inbound_rate_limited` close
    /// requested instead.
    pub(crate) async fn charge_error_reply(&self, player_id: &PlayerId) -> bool {
        self.connection_manager.charge_error_reply(player_id).await
    }

    /// Send an error message to a specific player, tracking back-pressure metrics.
    ///
    /// The reply charges the recipient's per-connection error-reply budget
    /// (issue #518). An exhausted budget withholds the reply: the budget's own
    /// farewell has been sent and the `4006 inbound_rate_limited` close
    /// requested instead.
    pub async fn send_error_to_player(
        &self,
        player_id: &PlayerId,
        message: String,
        error_code: Option<ErrorCode>,
    ) -> anyhow::Result<()> {
        send_error_to_player(
            self.connection_manager.as_ref(),
            self.message_coordinator.as_ref(),
            player_id,
            message,
            error_code,
        )
        .await
    }

    /// Send the `RoomJoinFailed` refusal for one join frame.
    ///
    /// Charged like every polite per-frame reply (issue #518): an exhausted
    /// budget withholds the refusal and closes with `4006` instead.
    pub(crate) async fn send_join_failure_to_player(
        &self,
        player_id: &PlayerId,
        reason: String,
        error_code: Option<ErrorCode>,
        operation_id: Option<crate::protocol::RoomOperationId>,
        source_close: Option<&ConnectionCloseSignal>,
        lifecycle_guard: &mut Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> anyhow::Result<()> {
        let message = (ServerMessage::RoomJoinFailed { reason, error_code })
            .correlate_room_operation(operation_id);
        self.send_refusal_to_source(player_id, source_close, lifecycle_guard, message)
            .await
    }

    /// Send the `SpectatorJoinFailed` refusal for one spectator-join frame.
    ///
    /// Charged like every polite per-frame reply (issue #518). A socket-dispatched
    /// caller passes its source close signal and lifecycle guard.
    pub(crate) async fn send_spectator_join_failure_to_player(
        &self,
        player_id: &PlayerId,
        reason: String,
        error_code: Option<ErrorCode>,
        operation_id: Option<crate::protocol::RoomOperationId>,
        source_close: Option<&ConnectionCloseSignal>,
        lifecycle_guard: &mut Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> anyhow::Result<()> {
        if source_close.is_some_and(|close| close.requested_reason().is_some()) {
            return Ok(());
        }
        let reply = (ServerMessage::SpectatorJoinFailed { reason, error_code })
            .correlate_room_operation(operation_id);
        self.send_refusal_to_source(player_id, source_close, lifecycle_guard, reply)
            .await
    }

    /// Send the `ReconnectionFailed` refusal for one reconnect frame.
    ///
    /// Charged like every polite per-frame reply (issue #518).
    pub(crate) async fn send_reconnection_failure_to_player(
        &self,
        player_id: &PlayerId,
        reason: String,
        error_code: ErrorCode,
        operation_id: Option<crate::protocol::RoomOperationId>,
    ) -> anyhow::Result<()> {
        if !self.connection_manager.charge_error_reply(player_id).await {
            return Ok(());
        }
        self.message_coordinator
            .send_to_player(
                player_id,
                Arc::new(
                    (ServerMessage::ReconnectionFailed { reason, error_code })
                        .correlate_room_operation(operation_id),
                ),
            )
            .await
    }

    /// Send the correlated terminal failure envelope for one room-operation
    /// frame.
    ///
    /// Charged like every polite per-frame reply (issue #518): refused-
    /// operation spam must not buy unbounded uncharged envelopes.
    pub(crate) async fn send_room_operation_failure_to_player(
        &self,
        player_id: &PlayerId,
        operation_id: crate::protocol::RoomOperationId,
        reason: impl Into<String>,
        error_code: Option<ErrorCode>,
    ) -> anyhow::Result<()> {
        if !self.connection_manager.charge_error_reply(player_id).await {
            return Ok(());
        }
        self.message_coordinator
            .send_to_player(
                player_id,
                Arc::new(ServerMessage::room_operation_failed(
                    operation_id,
                    reason,
                    error_code,
                )),
            )
            .await
    }

    /// Best-effort pre-close farewell: never waits on recipient queue
    /// capacity and never escalates (a trait-level contract of
    /// [`try_send_to_player`](crate::coordination::MessageCoordinator::try_send_to_player),
    /// which deliberately has no default implementation).
    ///
    /// For connections the caller is about to terminate (reaper eviction and
    /// similar lifecycle closes): the close itself carries the authoritative
    /// reason, so a full queue skips this advisory frame instead of stalling
    /// the teardown or reclassifying the close as a slow-consumer disconnect.
    /// Returns whether the frame was enqueued.
    pub async fn send_farewell_to_player(
        &self,
        player_id: &PlayerId,
        message: String,
        error_code: Option<ErrorCode>,
    ) -> bool {
        self.message_coordinator
            .try_send_to_player(
                player_id,
                Arc::new(ServerMessage::Error {
                    message,
                    error_code,
                }),
            )
            .await
            .unwrap_or(false)
    }

    pub async fn send_farewell_to_player_if(
        &self,
        player_id: &PlayerId,
        message: String,
        error_code: Option<ErrorCode>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> bool {
        self.message_coordinator
            .try_send_to_player_if(
                player_id,
                Arc::new(ServerMessage::Error {
                    message,
                    error_code,
                }),
                should_send,
            )
            .await
            .unwrap_or(false)
    }
}

/// Retain source order while close releases the lifecycle and cancels a
/// pending queued refusal. A started coordinator delivery still finishes.
pub(super) async fn send_source_refusal_on_socket(
    connections: Arc<super::connection_manager::ConnectionManager>,
    coordinator: Arc<dyn crate::coordination::MessageCoordinator>,
    player_id: PlayerId,
    close: ConnectionCloseSignal,
    guard: tokio::sync::OwnedMutexGuard<()>,
    message: ServerMessage,
) -> anyhow::Result<()> {
    let completion = tokio::spawn(async move {
        if close
            .while_open(connections.charge_error_reply(&player_id))
            .await
            != Some(true)
        {
            return Ok(());
        }
        let delivery = coordinator.send_refusal_on_socket(&player_id, &close, Arc::new(message));
        tokio::pin!(delivery);
        let mut close_listener = close.subscribe();
        tokio::select! {
            biased;
            _ = close_listener.closed() => {
                drop(guard);
                delivery.await
            }
            result = &mut delivery => result,
        }
    });
    completion
        .await
        .map_err(|error| anyhow::anyhow!("Source refusal transaction failed: {error}"))?
}
