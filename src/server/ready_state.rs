use crate::coordination::{
    ConnectionCloseSignal, MessageCoordinator, PlayerReadyError, RoomEventMutationGuard,
    RoomOperationCoordinatorTrait, RosterChanged, StartGameOutcome,
};
use crate::protocol::{ErrorCode, LobbyState, PlayerId, PlayerInfo, Room, RoomId, ServerMessage};
use std::sync::Arc;
use tokio::sync::OwnedMutexGuard;
use tokio::task::{JoinError, JoinHandle};

use super::{
    connection_manager::ConnectionManager, roster_retry::RosterRetry, ClientLifecycle,
    EnhancedGameServer,
};

/// The readiness a room snapshot (`RoomJoined`, `Reconnected`, `SpectatorJoined`)
/// must report for `room`.
///
/// Readiness lives in the coordinator while the room is open — the stored player
/// records stay `false` for the whole lobby. Finalization moves it: the
/// coordinator's entry is dropped and the final set is written into the room
/// record. Reading only one of the two would report an all-unready lobby before
/// the game starts, or an all-unready game after it.
pub(crate) async fn snapshot_ready_players(
    room: &Room,
    room_coordinator: &dyn RoomOperationCoordinatorTrait,
) -> Vec<PlayerId> {
    if room.lobby_state == LobbyState::Finalized {
        return room.ready_players.clone();
    }
    room_coordinator.current_ready_players(&room.id).await
}

/// Set snapshot flags without changing player or ready-list order.
/// Use bounded scratch storage within the shipped room limit and retain larger custom inputs.
pub(crate) fn apply_snapshot_readiness(players: &mut [PlayerInfo], ready_players: &[PlayerId]) {
    if players.len() >= 128 && ready_players.len() >= 128 {
        let mut inline = [PlayerId::nil(); u8::MAX as usize];
        let mut overflow;
        let ready = if let Some(ready) = inline.get_mut(..ready_players.len()) {
            ready.copy_from_slice(ready_players);
            ready
        } else {
            overflow = ready_players.to_vec();
            &mut overflow
        };
        ready.sort_unstable();
        for player in players {
            player.is_ready = ready.binary_search(&player.id).is_ok();
        }
    } else {
        for player in players {
            player.is_ready = ready_players.contains(&player.id);
        }
    }
}

struct LobbyCommandSource {
    close: ConnectionCloseSignal,
    lifecycle_guard: OwnedMutexGuard<()>,
}

impl LobbyCommandSource {
    async fn admit_room(
        &self,
        coordinator: &dyn MessageCoordinator,
        room_id: &RoomId,
    ) -> Option<RoomEventMutationGuard> {
        let room_guard = self
            .close
            .while_open(coordinator.lock_room_event_mutation(room_id))
            .await?;
        // The optimistic poll can acquire the gate as close is requested.
        // Order admission against close before the worker can change the room.
        self.close.commit_if_open(|| room_guard)
    }

    /// Keep replies ordered while the socket is open. On close, let teardown
    /// take the lifecycle while this task accounts for any started delivery.
    async fn send_refusal(
        self,
        connections: &ConnectionManager,
        coordinator: &dyn MessageCoordinator,
        player_id: &PlayerId,
        message: &str,
        error_code: ErrorCode,
    ) {
        let Self {
            close,
            lifecycle_guard,
        } = self;
        if close
            .while_open(connections.charge_error_reply(player_id))
            .await
            != Some(true)
        {
            return;
        }
        let reply = coordinator.send_to_player_on_socket(
            player_id,
            &close,
            Arc::new(ServerMessage::Error {
                message: message.to_string(),
                error_code: Some(error_code),
            }),
        );
        tokio::pin!(reply);
        let result = match close.while_open(&mut reply).await {
            Some(result) => result,
            None => {
                drop(lifecycle_guard);
                reply.await
            }
        };
        if let Err(error) = result {
            tracing::debug!(%player_id, %error, "Lobby refusal delivery failed");
        }
    }
}

/// Close stops the dispatch wait. The worker still owns admitted room work.
async fn observe_lobby_command(
    close: ConnectionCloseSignal,
    completion: JoinHandle<()>,
) -> Result<(), JoinError> {
    let mut listener = close.subscribe();
    tokio::select! {
        biased;
        result = completion => result,
        _ = listener.closed() => Ok(()),
    }
}

impl EnhancedGameServer {
    /// Pin the source before scheduling its command. Close can interrupt the wait.
    async fn lock_lobby_source(
        &self,
        player_id: &PlayerId,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) -> Option<LobbyCommandSource> {
        let lifecycle =
            source_lifecycle.or_else(|| self.connection_manager.client_lifecycle(player_id))?;
        let close = self
            .connection_manager
            .close_signal_for_lifecycle(player_id, &lifecycle)?;
        let lifecycle_guard = close
            .while_open(Arc::clone(&lifecycle).lock_owned())
            .await?;
        if lifecycle.player_id() != *player_id
            || !self
                .connection_manager
                .lifecycle_matches(player_id, &lifecycle)
        {
            return None;
        }
        Some(LobbyCommandSource {
            close,
            lifecycle_guard,
        })
    }

    /// Handle a player ready-state toggle under process-local room coordination.
    ///
    /// Readiness can be toggled at any time while the room is open; it no longer
    /// starts the game. The server broadcasts the updated lobby snapshot (with
    /// `all_ready`); finalization is driven by an explicit `StartGame`
    /// ([`Self::handle_start_game`]).
    pub async fn handle_player_ready(&self, player_id: &PlayerId) {
        self.handle_player_ready_from_lifecycle(player_id, None)
            .await;
    }

    pub(super) async fn handle_player_ready_from_lifecycle(
        &self,
        player_id: &PlayerId,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
        let routed = source_lifecycle.is_some();
        let Some(source) = self.lock_lobby_source(player_id, source_lifecycle).await else {
            return;
        };
        let activity = self.activity_refresh();
        let room_id = self.connection_manager.get_client_room(player_id);
        let room_coordinator = Arc::clone(&self.room_coordinator);
        let connection_manager = Arc::clone(&self.connection_manager);
        let message_coordinator = Arc::clone(&self.message_coordinator);
        let player_id = *player_id;
        let close = source.close.clone();
        // Use the same owned-task scheduling as the other room commands.
        let completion = tokio::spawn(async move {
            if source.close.requested_reason().is_some() {
                return;
            }
            let player_id = &player_id;
            let Some(room_id) = room_id else {
                source
                    .send_refusal(
                        &connection_manager,
                        message_coordinator.as_ref(),
                        player_id,
                        "Not in a room",
                        ErrorCode::NotInRoom,
                    )
                    .await;
                return;
            };
            let Some(room_guard) = source
                .admit_room(message_coordinator.as_ref(), &room_id)
                .await
            else {
                return;
            };
            if let Err(error) = room_coordinator
                .handle_player_ready_under_room_gate(&room_id, player_id, room_guard)
                .await
            {
                // The variant's own `error_code()` is the single source of truth for
                // classification (compiler-checked, unit-tested). Only a `Finalized`
                // room is a business rejection (`INVALID_ROOM_STATE`); every other
                // case is an infrastructure failure that MUST NOT masquerade as a
                // room-state error, or clients mishandle transient internal faults
                // as terminal business state. The message is presentation only.
                let error_code = error.error_code();
                let message = match &error {
                    PlayerReadyError::Finalized => {
                        "Cannot change ready status: the game has already started."
                    }
                    PlayerReadyError::RoomNotFound => "Room not found",
                    PlayerReadyError::Internal(_) => "Failed to update ready state",
                };
                tracing::debug!(
                    %player_id,
                    %error_code,
                    "Player ready toggle rejected: {error}"
                );
                source
                    .send_refusal(
                        &connection_manager,
                        message_coordinator.as_ref(),
                        player_id,
                        message,
                        error_code,
                    )
                    .await;
            } else if routed {
                activity
                    .refresh_while_open(player_id, Some(&source.close))
                    .await;
            }
        });
        if let Err(error) = observe_lobby_command(close, completion).await {
            tracing::error!(%player_id, %error, "Ready toggle transaction failed");
        }
    }

    /// Handle an explicit `StartGame`: finalize the lobby with its current
    /// members when every current player is ready and the sender is authorized.
    ///
    /// `max_players` is a ceiling, not a required count, so a partially-full
    /// room may start. Authorization: a designated authority may start;
    /// otherwise any member may. The coordinator commits `GameStarting`, the
    /// sticky v3 session decision, and all tailored `SessionPlan`s as one
    /// cancellation-independent exact-membership transaction. If the membership
    /// changes first, the start is decided again from the current members.
    pub async fn handle_start_game(&self, player_id: &PlayerId) {
        self.handle_start_game_from_lifecycle(player_id, None).await;
    }

    /// Pin the requesting connection and report the coordinator's current-roster decision.
    pub(super) async fn handle_start_game_from_lifecycle(
        &self,
        player_id: &PlayerId,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
        let routed = source_lifecycle.is_some();
        let Some(source) = self.lock_lobby_source(player_id, source_lifecycle).await else {
            return;
        };
        let activity = self.activity_refresh();
        let room_id = self.connection_manager.get_client_room(player_id);
        let publisher = room_id.map(|id| self.start_game_publisher(id));
        let room_coordinator = Arc::clone(&self.room_coordinator);
        let connection_manager = Arc::clone(&self.connection_manager);
        let message_coordinator = Arc::clone(&self.message_coordinator);
        let player_id = *player_id;
        let close = source.close.clone();
        // Use the same owned-task scheduling as the other room commands.
        let completion = tokio::spawn(async move {
            if source.close.requested_reason().is_some() {
                return;
            }
            let player_id = &player_id;
            let (Some(room_id), Some(publisher)) = (room_id, publisher) else {
                source
                    .send_refusal(
                        &connection_manager,
                        message_coordinator.as_ref(),
                        player_id,
                        "Not in a room",
                        ErrorCode::NotInRoom,
                    )
                    .await;
                return;
            };
            let mut retry = RosterRetry::new();
            let result = loop {
                let Some(room_guard) = source
                    .admit_room(message_coordinator.as_ref(), &room_id)
                    .await
                else {
                    return;
                };
                let result = room_coordinator
                    .start_game_under_room_gate(
                        &room_id,
                        player_id,
                        publisher.builder(),
                        room_guard,
                    )
                    .await;
                let roster_changed = result
                    .as_ref()
                    .is_err_and(|error| error.is::<RosterChanged>());
                if !roster_changed || !retry.wait(&source.close).await {
                    break result;
                }
            };
            let (message, error_code) = match result {
                Ok(StartGameOutcome::Started(_)) => {
                    if routed {
                        activity
                            .refresh_while_open(player_id, Some(&source.close))
                            .await;
                    }
                    return;
                }
                Ok(StartGameOutcome::NotReady) => (
                    "Cannot start the game: every player must be ready first.",
                    ErrorCode::GameStartNotReady,
                ),
                Ok(StartGameOutcome::Forbidden) => (
                    "Only a current member may start; when authority is set, that player must start.",
                    ErrorCode::GameStartForbidden,
                ),
                Ok(StartGameOutcome::AlreadyStarted) => (
                    "The game has already started.",
                    ErrorCode::InvalidRoomState,
                ),
                Err(e) => {
                    // Storage failed, or a player without a connection kept its
                    // seat longer than a socket teardown can take.
                    tracing::debug!("Player {:?} attempted to start the game: {}", player_id, e);
                    ("Failed to start the game", ErrorCode::InternalError)
                }
            };
            source
                .send_refusal(
                    &connection_manager,
                    message_coordinator.as_ref(),
                    player_id,
                    message,
                    error_code,
                )
                .await;
        });
        if let Err(error) = observe_lobby_command(close, completion).await {
            tracing::error!(%player_id, %error, "Game start transaction failed");
        }
    }
}
