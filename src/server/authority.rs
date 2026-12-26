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
            let _lifecycle_guard = lifecycle_guard;
            let player_id = &player_id;
            let Some(room_id) = room_id else {
                if close.requested_reason().is_some() {
                    return;
                }
                tracing::warn!(%player_id, "Player not in room for authority request");
                // The refusal is a polite per-frame reply: it charges the
                // per-connection error-reply budget (issue #518), so a
                // roomless RequestAuthority flood cannot buy unbounded denials.
                if !connection_manager.charge_error_reply(player_id).await {
                    return;
                }
                if let Err(e) = message_coordinator
                    .send_to_player(
                        player_id,
                        Arc::new(ServerMessage::AuthorityResponse {
                            granted: false,
                            reason: Some("Not in a room".to_string()),
                            error_code: Some(ErrorCode::NotInRoom),
                        }),
                    )
                    .await
                {
                    tracing::error!(%player_id, "Failed to send via coordinator: {}", e);
                }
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

                    // Charged like the direct refusal above (issue #518).
                    if !connection_manager.charge_error_reply(player_id).await {
                        return;
                    }
                    if let Err(e) = message_coordinator
                        .send_to_player(
                            player_id,
                            Arc::new(ServerMessage::AuthorityResponse {
                                granted: false,
                                reason: Some("Internal error".to_string()),
                                error_code: Some(ErrorCode::InternalError),
                            }),
                        )
                        .await
                    {
                        tracing::error!(
                            %player_id,
                            "Failed to send error response via coordinator: {}",
                            e
                        );
                    }
                }
            }
        });
        if let Err(error) = completion.await {
            tracing::error!(%player_id, %error, "Authority request transaction failed");
        }
    }
}
