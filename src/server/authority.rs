use crate::coordination::{ConnectionCloseSignal, MessageCoordinator};
use crate::protocol::{ErrorCode, PlayerId, ServerMessage};
use std::sync::Arc;

use super::{ClientLifecycle, EnhancedGameServer};

impl EnhancedGameServer {
    /// Handle an authority request under process-local room coordination.
    pub async fn handle_authority_request(&self, player_id: &PlayerId, become_authority: bool) {
        self.handle_authority_request_from_lifecycle(player_id, become_authority, None)
            .await;
    }

    pub(super) async fn handle_authority_request_from_lifecycle(
        &self,
        player_id: &PlayerId,
        become_authority: bool,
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

        tracing::info!(%player_id, %become_authority, "Server handling authority request");

        let room_id = self.connection_manager.get_client_room(player_id);

        let room_coordinator = Arc::clone(&self.room_coordinator);
        let connection_manager = Arc::clone(&self.connection_manager);
        let message_coordinator = Arc::clone(&self.message_coordinator);
        let activity = self.activity_refresh();
        let player_id = *player_id;
        let completion = tokio::spawn(async move {
            let player_id = &player_id;
            let Some(room_id) = room_id else {
                if close.requested_reason().is_some() {
                    return;
                }
                tracing::warn!(%player_id, "Player not in room for authority request");
                send_authority_refusal(
                    &connection_manager,
                    message_coordinator.as_ref(),
                    *player_id,
                    &close,
                    lifecycle_guard,
                    "Not in a room",
                    ErrorCode::NotInRoom,
                )
                .await;
                return;
            };
            match room_coordinator
                .handle_socket_authority_request(&room_id, player_id, become_authority, &close)
                .await
            {
                Ok(None) => {}
                Ok(Some(outcome)) => {
                    tracing::info!(
                        %player_id,
                        granted = outcome.granted(),
                        denial = ?outcome.denial(),
                        "Authority request processed"
                    );
                    // A denial is a 1:1 refusal reply to an unbudgeted request
                    // kind, so it charges the per-connection error-reply budget
                    // (issue #518). The coordinator's FIFO job may already have
                    // enqueued this one response; the charge still pins the
                    // semantic `4006` close at the first exhausted observation,
                    // and the pinned close stops later frames from producing
                    // further denials.
                    if outcome.denial().is_some() {
                        connection_manager.charge_error_reply(player_id).await;
                    } else if routed {
                        activity.refresh_while_open(player_id, Some(&close)).await;
                    }
                }
                Err(e) => {
                    tracing::error!("Authority request failed: {}", e);

                    send_authority_refusal(
                        &connection_manager,
                        message_coordinator.as_ref(),
                        *player_id,
                        &close,
                        lifecycle_guard,
                        "Internal error",
                        ErrorCode::InternalError,
                    )
                    .await;
                }
            }
        });
        if let Err(error) = completion.await {
            tracing::error!(%player_id, %error, "Authority request transaction failed");
        }
    }
}

async fn send_authority_refusal(
    connection_manager: &super::connection_manager::ConnectionManager,
    message_coordinator: &dyn MessageCoordinator,
    player_id: PlayerId,
    close: &ConnectionCloseSignal,
    lifecycle_guard: tokio::sync::OwnedMutexGuard<()>,
    reason: &str,
    error_code: ErrorCode,
) {
    let charge = connection_manager.charge_error_reply(&player_id);
    if close.while_open(charge).await != Some(true) {
        drop(lifecycle_guard);
        return;
    }
    let response = Arc::new(ServerMessage::AuthorityResponse {
        granted: false,
        reason: Some(reason.to_string()),
        error_code: Some(error_code),
    });
    let delivery = message_coordinator.send_to_player_on_socket(&player_id, close, response);
    tokio::pin!(delivery);
    if let Some(Err(error)) = close.while_open(&mut delivery).await {
        tracing::error!(%player_id, %error, "Failed to send authority refusal");
    }
    drop(lifecycle_guard);
}
