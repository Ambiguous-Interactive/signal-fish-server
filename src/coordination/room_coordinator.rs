//! Room operation coordination for process-local state management.
//!
//! This module provides coordinators for managing room operations (lobby transitions,
//! authority transfers, player ready states) with in-memory locking to ensure
//! consistency inside one server process.

use anyhow::Result;
use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::database::{AuthorityDenial, AuthorityOutcome};
use crate::protocol::{PeerConnectionInfo, PlayerId, PlayerInfo, RoomId};

use super::{
    ConnectionCloseSignal, MessageCoordinator, RoomEventCompletion, RoomEventMutationGuard,
    RoomMemberRouteLease, RoomMessageTransactionOutcome, RoomRecipientMessages,
};

/// Snapshot of a room at finalization, used to build the capability-aware
/// `GameStarting` and v3 `SessionPlan` publication from one member snapshot.
///
/// Returned by [`RoomOperationCoordinatorTrait::handle_start_game`] on the
/// finalize path (all current players ready and the sender authorized).
#[derive(Debug, Clone)]
pub struct FinalizedRoom {
    /// The room's game name (used for per-game topology selection).
    pub game_name: String,
    /// The current authority player, if any (preferred host in `host` topology).
    pub authority_player: Option<PlayerId>,
    /// The finalized member list (the players that received `GameStarting`).
    pub members: Vec<PlayerInfo>,
}

/// The complete outbound publication associated with one successful game start.
///
/// `after_game_starting` records the sticky session decision and its metrics
/// after every `GameStarting` frame is queued and before any tailored plan. It
/// runs under the same final routing snapshot as the reserved message batches.
pub struct StartGamePublication {
    pub recipient_messages: Vec<RoomRecipientMessages>,
    pub after_game_starting: Box<dyn FnOnce() + Send + 'static>,
}

/// Builds the capability-aware publication once the coordinator has captured
/// the exact finalized member snapshot and uniform `GameStarting` frame.
pub type StartGamePublicationBuilder = Box<
    dyn FnOnce(&FinalizedRoom, Arc<crate::protocol::ServerMessage>) -> StartGamePublication
        + Send
        + 'static,
>;

/// The roster changed between the check and the commit of a publication.
///
/// Nothing was stored or sent. A new attempt can use the current roster.
#[derive(Debug, thiserror::Error)]
#[error("room membership changed before the publication")]
pub(crate) struct RosterChanged;

impl StartGamePublication {
    fn game_starting_only(
        finalized: &FinalizedRoom,
        game_starting: Arc<crate::protocol::ServerMessage>,
    ) -> Self {
        Self {
            recipient_messages: finalized
                .members
                .iter()
                .map(|member| RoomRecipientMessages {
                    player_id: member.id,
                    first_phase: 0,
                    messages: vec![Arc::clone(&game_starting)],
                })
                .collect(),
            after_game_starting: Box::new(|| {}),
        }
    }
}

/// The outcome of an explicit `StartGame`
/// ([`RoomOperationCoordinatorTrait::handle_start_game`]).
#[derive(Debug, Clone)]
pub enum StartGameOutcome {
    /// The room finalized and its complete start publication was committed.
    Started(FinalizedRoom),
    /// Not every current player is ready (maps to `GAME_START_NOT_READY`).
    NotReady,
    /// The sender is absent from the effective room roster or another member
    /// holds authority (maps to `GAME_START_FORBIDDEN`).
    Forbidden,
    /// The room is already `Finalized` (maps to `INVALID_ROOM_STATE`).
    AlreadyStarted,
}

/// Why a `PlayerReady` toggle failed
/// ([`RoomOperationCoordinatorTrait::handle_player_ready`]).
///
/// Typed so the caller maps each case to the correct client `ErrorCode` by an
/// exhaustive `match` — never by inspecting an error string. Only [`Self::Finalized`]
/// is a business rejection the client should surface as a room-state error; the
/// other variants are infrastructure failures that must NOT masquerade as one
/// (see `src/server/ready_state.rs`).
#[derive(Debug)]
pub enum PlayerReadyError {
    /// The room is `Finalized` — the game already started, so further ready
    /// toggles are rejected (maps to `INVALID_ROOM_STATE`).
    Finalized,
    /// The room no longer exists (maps to `ROOM_NOT_FOUND`).
    RoomNotFound,
    /// An unexpected infrastructure failure — lock acquisition, storage, or the
    /// lobby broadcast (maps to `INTERNAL_ERROR`).
    Internal(anyhow::Error),
}

impl PlayerReadyError {
    /// The client-facing [`crate::protocol::ErrorCode`] for this failure.
    ///
    /// Only [`Self::Finalized`] is a business rejection (`INVALID_ROOM_STATE`);
    /// the rest are infrastructure faults that must surface as `ROOM_NOT_FOUND`
    /// or `INTERNAL_ERROR`, never as a room-state error.
    pub fn error_code(&self) -> crate::protocol::ErrorCode {
        match self {
            Self::Finalized => crate::protocol::ErrorCode::InvalidRoomState,
            Self::RoomNotFound => crate::protocol::ErrorCode::RoomNotFound,
            Self::Internal(_) => crate::protocol::ErrorCode::InternalError,
        }
    }
}

impl std::fmt::Display for PlayerReadyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Finalized => {
                write!(f, "the game has already started (room is Finalized)")
            }
            Self::RoomNotFound => write!(f, "room not found"),
            Self::Internal(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for PlayerReadyError {}

/// Trait for room operation coordination
#[async_trait]
pub trait RoomOperationCoordinatorTrait: Send + Sync {
    /// Promote an occupied Waiting room; return false when no transition applies.
    async fn transition_room_to_lobby(&self, room_id: &RoomId) -> Result<bool>;

    /// Store and announce a transfer to a current member of an authority-enabled room.
    ///
    /// Return false without publication when storage refuses the assignment.
    async fn coordinate_authority_transfer(
        &self,
        room_id: &RoomId,
        new_authority: &PlayerId,
    ) -> Result<bool>;

    /// Execute a distributed operation on a room
    async fn execute_distributed_operation(&self, operation: &str, room_id: &RoomId) -> Result<()>;

    /// Handle authority request from a player.
    ///
    /// The returned outcome is the same decision the requester's
    /// `AuthorityResponse` carries, including the typed refusal cause.
    async fn handle_authority_request(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        become_authority: bool,
    ) -> Result<AuthorityOutcome>;

    /// Handle a player ready-state toggle.
    ///
    /// Records the toggle and broadcasts the updated `LobbyStateChanged` (with
    /// `all_ready` once every current player is ready). Readiness no longer
    /// starts the game — finalization is driven by an explicit `StartGame`
    /// ([`Self::handle_start_game`]).
    async fn handle_player_ready(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        app_id: Option<Uuid>,
    ) -> std::result::Result<(), PlayerReadyError>;

    /// Handle an explicit `StartGame` from `player_id`.
    ///
    /// Finalizes the room with its *current* members when every current player
    /// is ready and the sender is authorized (the room's authority, or any
    /// member if no authority is set). See [`StartGameOutcome`].
    async fn handle_start_game(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
    ) -> Result<StartGameOutcome>;

    /// Start a game with one pre-reserved, exact-membership publication that
    /// includes `GameStarting`, sticky session state, and tailored plans.
    async fn handle_start_game_with_publication(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        build_publication: StartGamePublicationBuilder,
    ) -> Result<StartGameOutcome>;

    /// The current ready set for a room, filtered to present members.
    ///
    /// The live ready state is tracked by the coordinator (not persisted to the
    /// room record until finalize), so `RoomJoined` / `Reconnected` must read it
    /// from here to report an accurate ready set to a player joining a lobby that
    /// already has ready members. Rooms without a live entry resolve to the
    /// durable record: a finalized room reports its persisted ready set (the
    /// start transaction drops the entry when it commits), and an open room —
    /// where the entry's absence only means nobody toggled yet — reports empty.
    async fn current_ready_players(&self, room_id: &RoomId) -> Vec<PlayerId>;

    /// Clear ready players for a room
    async fn clear_ready_players(&self, room_id: &RoomId) -> Result<()>;

    /// Forget one player's readiness in a room.
    ///
    /// Readiness belongs to a membership, not to a player id: reads filter the
    /// set by current membership, which silently reinstates a departed member's
    /// readiness if that same id joins the room again. The JOIN path calls this
    /// so a new membership always starts unready. Reconnection deliberately does
    /// not: it resumes the same membership rather than creating a new one.
    async fn forget_player_ready(&self, room_id: &RoomId, player_id: &PlayerId);

    /// Snapshot the room ids that currently hold a ready-state entry.
    ///
    /// The maintenance prune sweep uses this to reclaim entries for rooms that
    /// no longer exist — the all-paths backstop to [`Self::clear_ready_players`]
    /// (mirrors the server's `prune_active_session_plans`).
    async fn ready_player_room_ids(&self) -> Vec<RoomId>;
}

/// In-memory room operation coordinator
#[derive(Clone)]
pub struct InMemoryRoomOperationCoordinator {
    coordinator: Arc<dyn MessageCoordinator>,
    database: Arc<dyn crate::database::GameDatabase>,
    /// Track ready players per room for in-memory coordinator
    ready_players: Arc<RwLock<HashMap<RoomId, HashSet<PlayerId>>>>,
    /// Records this coordinator's room-uniform broadcasts (`LobbyStateChanged`
    /// / uniform `AuthorityChanged`) for reconnection replay; `None` when
    /// reconnection is disabled. The per-player customized `AuthorityChanged`
    /// (`you_are_authority` differs by recipient) and the per-recipient
    /// `GameStarting` are deliberately NOT recorded.
    reconnection_manager: Option<Arc<crate::reconnection::ReconnectionManager>>,
}

/// Reuse the stored roster for unique, sorted effective-membership lookup.
pub(crate) fn effective_room_members(
    mut stored: Vec<PlayerId>,
    routed: Option<Vec<PlayerId>>,
) -> Vec<PlayerId> {
    stored.sort_unstable();
    stored.dedup();
    if let Some(mut routed) = routed {
        routed.sort_unstable();
        stored.retain(|id| routed.binary_search(id).is_ok());
    }
    stored
}

async fn send_authority_response(
    coordinator: &dyn MessageCoordinator,
    player_id: &PlayerId,
    response: crate::protocol::ServerMessage,
    close: &ConnectionCloseSignal,
) -> Result<()> {
    close
        .while_open(coordinator.send_to_player_on_socket(player_id, close, Arc::new(response)))
        .await
        .unwrap_or(Ok(()))
}

fn authority_replay_hook<'a>(
    reconnection_manager: Option<Arc<crate::reconnection::ReconnectionManager>>,
    room_id: RoomId,
    message: Arc<crate::protocol::ServerMessage>,
) -> Box<
    dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
        + Send
        + 'a,
> {
    Box::new(move || {
        Box::pin(async move {
            if let Some(reconnection_manager) = reconnection_manager {
                reconnection_manager
                    .record_room_event(&room_id, message.as_ref())
                    .await;
            }
        })
    })
}

impl InMemoryRoomOperationCoordinator {
    /// Create a new in-memory room operation coordinator
    pub fn new(
        coordinator: Arc<dyn MessageCoordinator>,
        database: Arc<dyn crate::database::GameDatabase>,
        reconnection_manager: Option<Arc<crate::reconnection::ReconnectionManager>>,
    ) -> Self {
        Self {
            coordinator,
            database,
            ready_players: Arc::new(RwLock::new(HashMap::new())),
            reconnection_manager,
        }
    }

    /// Commit a room-uniform replay record and its live broadcast under one
    /// routing snapshot. Reconnect registration takes the write side of that
    /// snapshot, so it observes the event through replay or live delivery,
    /// never both.
    fn enqueue_replayable_room_event(
        &self,
        room_id: &RoomId,
        message: crate::protocol::ServerMessage,
        mutation_guard: RoomEventMutationGuard,
    ) -> RoomEventCompletion {
        let message = Arc::new(message);
        let replay_message = Arc::clone(&message);
        let reconnection_manager = self.reconnection_manager.clone();
        let replay_room_id = *room_id;
        let coordinator = Arc::clone(&self.coordinator);
        self.coordinator.enqueue_room_event(
            mutation_guard,
            Box::new(move || {
                Box::pin(async move {
                    coordinator
                        .broadcast_to_room_with_hook(
                            &replay_room_id,
                            message,
                            Box::new(move || {
                                Box::pin(async move {
                                    if let Some(reconnection_manager) = reconnection_manager {
                                        reconnection_manager
                                            .record_room_event(
                                                &replay_room_id,
                                                replay_message.as_ref(),
                                            )
                                            .await;
                                    }
                                })
                            }),
                        )
                        .await
                })
            }),
        )
    }

    /// Attempt the response before publishing a committed role, even if the response fails.
    fn enqueue_authority_result(
        &self,
        room_id: &RoomId,
        player_id: PlayerId,
        response: crate::protocol::ServerMessage,
        authority_player: Option<PlayerId>,
        mutation_guard: RoomEventMutationGuard,
        source_close: Option<ConnectionCloseSignal>,
    ) -> RoomEventCompletion {
        let coordinator = Arc::clone(&self.coordinator);
        let reconnection_manager = self.reconnection_manager.clone();
        let event_room_id = *room_id;
        self.coordinator.enqueue_room_event(
            mutation_guard,
            Box::new(move || {
                Box::pin(async move {
                    let message = Arc::new(crate::protocol::ServerMessage::AuthorityChanged {
                        authority_player,
                        you_are_authority: false,
                    });
                    let replay_message = Arc::clone(&message);
                    let (response_result, change_result, publication_result) =
                        if let Some(close) = source_close.as_ref() {
                            let response_result = send_authority_response(
                                coordinator.as_ref(),
                                &player_id,
                                response,
                                close,
                            )
                            .await;
                            let change_result = send_authority_response(
                                coordinator.as_ref(),
                                &player_id,
                                (*message).clone(),
                                close,
                            )
                            .await;
                            let (_drain_tx, drain_rx) = tokio::sync::watch::channel(false);
                            let should_send = || true;
                            let publication_result = coordinator
                                .broadcast_to_room_except_if_with_hook(
                                    &event_room_id,
                                    &player_id,
                                    message,
                                    &should_send,
                                    drain_rx,
                                    authority_replay_hook(
                                        reconnection_manager,
                                        event_room_id,
                                        replay_message,
                                    ),
                                )
                                .await;
                            (response_result, change_result, publication_result)
                        } else {
                            let response_result = coordinator
                                .send_to_player(&player_id, Arc::new(response))
                                .await;
                            let publication_result = coordinator
                                .broadcast_to_room_with_hook(
                                    &event_room_id,
                                    message,
                                    authority_replay_hook(
                                        reconnection_manager,
                                        event_room_id,
                                        replay_message,
                                    ),
                                )
                                .await;
                            (response_result, Ok(()), publication_result)
                        };
                    response_result?;
                    change_result?;
                    publication_result
                })
            }),
        )
    }
}

impl InMemoryRoomOperationCoordinator {
    /// Run an admitted toggle and turn a worker failure into a typed refusal.
    pub(crate) async fn handle_player_ready_under_room_gate(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        room_guard: RoomEventMutationGuard,
    ) -> std::result::Result<(), PlayerReadyError> {
        let coordinator = self.clone();
        let room_id = *room_id;
        let player_id = *player_id;
        tokio::spawn(async move {
            coordinator
                .apply_player_ready(room_id, player_id, room_guard)
                .await
        })
        .await
        .map_err(|error| {
            PlayerReadyError::Internal(anyhow::anyhow!("Owned ready toggle task failed: {error}"))
        })?
    }

    /// Commit and publish a ready toggle even if its caller is canceled.
    async fn apply_player_ready(
        self,
        room_id: RoomId,
        player_id: PlayerId,
        room_guard: RoomEventMutationGuard,
    ) -> std::result::Result<(), PlayerReadyError> {
        let room_id = &room_id;
        let player_id = &player_id;
        let mut mutation_guard = Some(room_guard);

        let mut completion = None;
        let result = async {
            // Get current room state to check if it has enough players for lobby actions
            let lobby_state = match self.database.get_room_lobby_state(room_id).await {
                Ok(Some(state)) => state,
                Ok(None) => {
                    return Err(PlayerReadyError::RoomNotFound);
                }
                Err(e) => {
                    return Err(PlayerReadyError::Internal(
                        e.context("failed to load room for ready toggle"),
                    ));
                }
            };

            // Readiness can be toggled any time the room is open (`max_players`
            // is a ceiling, not a required count); only a `Finalized` room — the
            // game already started — rejects further ready toggles.
            if lobby_state == crate::protocol::LobbyState::Finalized {
                return Err(PlayerReadyError::Finalized);
            }

            // Fetch the live membership first so readiness is computed over the
            // current players (a departed player must not count toward
            // `all_ready`, nor linger in the broadcast ready list).
            let room_players = match self.database.get_room_player_ids(room_id).await {
                Ok(players) => players,
                Err(e) => {
                    return Err(PlayerReadyError::Internal(
                        e.context("failed to load room membership for ready toggle"),
                    ));
                }
            };
            let mut routes = self.coordinator.lease_room_routes(room_id).await
                .map_err(PlayerReadyError::Internal)?;
            let current_ids = effective_room_members(room_players, routes.player_ids.take());

            // Membership gates the toggle: a caller whose membership row just
            // vanished (teardown racing the toggle between the caller's room
            // lookup and the membership read above) is refused exactly like any
            // other unknown membership. Toggling anyway would mint an empty
            // ready entry for a live room and publish a stale lobby snapshot.
            if current_ids.binary_search(player_id).is_err() {
                return Err(PlayerReadyError::RoomNotFound);
            }

            if lobby_state == crate::protocol::LobbyState::Waiting {
                self.database.transition_room_to_lobby(room_id).await.map_err(|error| {
                    PlayerReadyError::Internal(error.context("failed to promote room for ready toggle"))
                })?;
            }

            // Toggle player ready state in ready_players map
            let storage = self.database.lease_room_readiness(room_id, &current_ids).await
                .map_err(PlayerReadyError::Internal)?;
            match storage.lobby_state {
                Some(crate::protocol::LobbyState::Finalized) => return Err(PlayerReadyError::Finalized),
                Some(crate::protocol::LobbyState::Lobby) if storage.members_present => {},
                _ => return Err(PlayerReadyError::RoomNotFound),
            }
            let mut ready_map = self.ready_players.write().await;
            let room_ready_players = ready_map.entry(*room_id).or_insert_with(HashSet::new);

            let was_ready = room_ready_players.contains(player_id);
            if was_ready {
                room_ready_players.remove(player_id);
            } else {
                room_ready_players.insert(*player_id);
            }
            // Drop any ids that are no longer current members (departed players).
            room_ready_players.retain(|id| current_ids.binary_search(id).is_ok());

            let ready_players_vec: Vec<PlayerId> = room_ready_players.iter().copied().collect();

            // Every current player ready (min 1). Robust to a ready id that just
            // departed: membership, not a raw count, decides `all_ready`.
            let all_ready = !current_ids.is_empty()
                && current_ids
                    .iter()
                    .all(|player| room_ready_players.contains(player));

            drop(storage);
            drop(ready_map);
            drop(routes);

            // Readiness no longer starts the game. `max_players` is a ceiling,
            // not a required count, and the game begins only on an explicit
            // `StartGame` (see `handle_start_game`) — so a `PlayerReady` toggle
            // just records readiness; the new lobby snapshot (with `all_ready`
            // so clients know `StartGame` is now permitted) is broadcast after
            // the lock releases below.
            tracing::info!(%room_id, %player_id, ready = !was_ready, "Player ready state toggled (in-memory)");
            let message = crate::protocol::ServerMessage::LobbyStateChanged {
                lobby_state: crate::protocol::LobbyState::Lobby,
                ready_players: ready_players_vec,
                all_ready,
            };
            let Some(ready_guard) = mutation_guard.take() else {
                return Err(PlayerReadyError::Internal(anyhow::anyhow!(
                    "ready mutation guard was unavailable before publication"
                )));
            };
            completion = Some(self.enqueue_replayable_room_event(room_id, message, ready_guard));
            Ok(())
        }
        .await;

        // Broadcast outside the critical section: delivery can be
        // backpressured by a slow recipient and must never hold the room gate.
        drop(mutation_guard);

        match result {
            Ok(()) => {
                let Some(completion) = completion else {
                    return Err(PlayerReadyError::Internal(anyhow::anyhow!(
                        "successful ready toggle did not enqueue its publication"
                    )));
                };
                completion.await.map_err(PlayerReadyError::Internal)?;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
}

#[async_trait]
impl RoomOperationCoordinatorTrait for InMemoryRoomOperationCoordinator {
    /// Promote a Waiting room only when its effective seated membership is nonempty.
    async fn transition_room_to_lobby(&self, room_id: &RoomId) -> Result<bool> {
        let mutation_guard = self.coordinator.lock_room_event_mutation(room_id).await;

        // Enter the lobby exactly once. All fallible snapshot work happens
        // before persistence changes. The room-event guard keeps membership
        // and ready-state mutations out of this snapshot until the resulting
        // event has committed.
        match self.database.get_room_lobby_state(room_id).await {
            Ok(Some(crate::protocol::LobbyState::Waiting)) => {}
            Ok(Some(_)) => {
                drop(mutation_guard);
                return Ok(false);
            }
            Ok(None) => {
                drop(mutation_guard);
                return Err(anyhow::anyhow!("Room not found"));
            }
            Err(error) => {
                drop(mutation_guard);
                return Err(anyhow::anyhow!("Failed to get room: {error}"));
            }
        }

        let room_players = self.database.get_room_player_ids(room_id).await?;
        if room_players.is_empty() {
            return Ok(false);
        }
        let mut routes = self.coordinator.lease_room_routes(room_id).await?;
        let current_ids = effective_room_members(room_players, routes.player_ids.take());
        if current_ids.is_empty() {
            return Ok(false);
        }
        let (mut ready_players, all_ready) = {
            let ready_map = self.ready_players.read().await;
            let ready_set = ready_map.get(room_id);
            let ready_players: Vec<PlayerId> = ready_set
                .into_iter()
                .flat_map(|ready| ready.iter().copied())
                .filter(|id| current_ids.binary_search(id).is_ok())
                .collect();
            let all_ready = current_ids
                .iter()
                .all(|player_id| ready_set.is_some_and(|ready| ready.contains(player_id)));
            (ready_players, all_ready)
        };
        ready_players.sort_unstable();
        let message = crate::protocol::ServerMessage::LobbyStateChanged {
            lobby_state: crate::protocol::LobbyState::Lobby,
            ready_players,
            all_ready,
        };

        // From the first durable mutation onward this task owns the room
        // mutation guard. Dropping the caller only detaches its join handle;
        // the transition still reaches the synchronous FIFO enqueue.
        let coordinator = self.clone();
        let room_id = *room_id;
        let transaction = tokio::spawn(async move {
            let transition = coordinator
                .database
                .transition_room_to_lobby(&room_id)
                .await;
            drop(routes);
            let completion = match transition {
                Ok(true) => {
                    coordinator.enqueue_replayable_room_event(&room_id, message, mutation_guard)
                }
                Ok(false) => return Ok(false),
                Err(error) => {
                    return Err(error);
                }
            };

            // Delivery backpressure never holds the room mutation gate; the
            // FIFO job itself retains it.
            completion.await?;
            tracing::info!(%room_id, "Room transitioned to lobby state (in-memory)");
            Ok(true)
        });

        transaction
            .await
            .map_err(|error| anyhow::anyhow!("Owned lobby transition task failed: {error}"))?
    }

    /// Commit a validated role assignment before publishing its ordered event.
    async fn coordinate_authority_transfer(
        &self,
        room_id: &RoomId,
        new_authority: &PlayerId,
    ) -> Result<bool> {
        let mutation_guard = self.coordinator.lock_room_event_mutation(room_id).await;
        let coordinator = self.clone();
        let room_id = *room_id;
        let new_authority = *new_authority;
        tokio::spawn(async move {
            if !coordinator
                .database
                .update_room_authority(&room_id, Some(new_authority))
                .await?
            {
                return Ok(false);
            }
            let message = crate::protocol::ServerMessage::AuthorityChanged {
                authority_player: Some(new_authority),
                you_are_authority: false,
            };
            coordinator
                .enqueue_replayable_room_event(&room_id, message, mutation_guard)
                .await?;
            tracing::info!(%room_id, %new_authority, "Room authority transferred");
            Ok(true)
        })
        .await
        .map_err(|error| anyhow::anyhow!("Owned authority transfer task failed: {error}"))?
    }

    async fn execute_distributed_operation(&self, operation: &str, room_id: &RoomId) -> Result<()> {
        // For in-memory implementation, just log the operation
        tracing::info!(%room_id, %operation, "Executed distributed operation (in-memory)");
        Ok(())
    }

    /// Recheck live routing before committing and publishing an owned authority change.
    async fn handle_authority_request(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        become_authority: bool,
    ) -> Result<AuthorityOutcome> {
        let admission = self.prepare_authority_request(room_id, player_id).await?;
        self.complete_authority_request(room_id, player_id, become_authority, admission, None)
            .await
    }

    async fn handle_player_ready(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        _app_id: Option<Uuid>,
    ) -> std::result::Result<(), PlayerReadyError> {
        let room_guard = self.coordinator.lock_room_event_mutation(room_id).await;
        self.handle_player_ready_under_room_gate(room_id, player_id, room_guard)
            .await
    }

    /// Handle an explicit `StartGame`: finalize the room with its *current*
    /// members when every current player is ready and the sender is permitted
    /// to start (the room's authority, or any member if no authority is set).
    ///
    /// Returns the [`StartGameOutcome`]: `Started(FinalizedRoom)` after the
    /// complete publication commits, or a rejection variant the caller maps to
    /// the matching `ErrorCode`.
    async fn handle_start_game(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
    ) -> Result<StartGameOutcome> {
        self.handle_start_game_with_publication(
            room_id,
            player_id,
            Box::new(|finalized, game_starting| {
                StartGamePublication::game_starting_only(finalized, game_starting)
            }),
        )
        .await
    }

    async fn handle_start_game_with_publication(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        build_publication: StartGamePublicationBuilder,
    ) -> Result<StartGameOutcome> {
        let room_guard = self.coordinator.lock_room_event_mutation(room_id).await;
        self.start_game_under_room_gate(room_id, player_id, build_publication, room_guard)
            .await
    }

    /// Return a membership-filtered ready snapshot without holding its lock during storage reads.
    async fn current_ready_players(&self, room_id: &RoomId) -> Vec<PlayerId> {
        // Snapshot the set without holding the lock across either DB await
        // below: the guard scope closes before any await, so a snapshot can
        // never block a concurrent toggle, clear, forget, or finalize
        // entry-drop for the duration of a database read.
        let live_entry: Option<Vec<PlayerId>> = {
            let ready_map = self.ready_players.read().await;
            ready_map
                .get(room_id)
                .map(|ready| ready.iter().copied().collect())
        };
        let Some(mut ready_players) = live_entry else {
            // No live entry: either nobody has toggled yet, or the room
            // finalized and the start transaction dropped the entry. Prefer
            // the durable record so a snapshot that straddles finalization
            // reports the finalized ready set instead of an all-unready game;
            // an open room falls through to empty (nobody ready yet).
            return match self
                .database
                .get_finalized_room_ready_players(room_id)
                .await
            {
                Ok(ready_players) => ready_players.unwrap_or_default(),
                Err(error) => {
                    tracing::warn!(
                        %room_id,
                        error = %error,
                        "Failed to load the finalized room for the readiness snapshot; failing closed to an empty set"
                    );
                    Vec::new()
                }
            };
        };
        // Filter to present members so an id that departed without a toggle is
        // never reported as ready. A failed membership read fails closed to an
        // empty set: reporting the unfiltered set would fabricate readiness for
        // departed members precisely when the data is known-stale.
        match self
            .database
            .retain_room_player_ids(room_id, &mut ready_players)
            .await
        {
            Ok(()) => ready_players,
            Err(error) => {
                tracing::warn!(
                    %room_id,
                    error = %error,
                    "Failed to load room members for the readiness snapshot; failing closed to an empty set"
                );
                Vec::new()
            }
        }
    }

    async fn clear_ready_players(&self, room_id: &RoomId) -> Result<()> {
        // Clear ready players from the in-memory coordinator map
        let mut ready_map = self.ready_players.write().await;
        ready_map.remove(room_id);
        tracing::info!(%room_id, "Cleared ready players from coordinator (in-memory)");
        Ok(())
    }

    async fn forget_player_ready(&self, room_id: &RoomId, player_id: &PlayerId) {
        let mut ready_map = self.ready_players.write().await;
        let Some(room_ready_players) = ready_map.get_mut(room_id) else {
            return;
        };
        if !room_ready_players.remove(player_id) {
            return;
        }
        // Keep the map free of empty sets so a lobby that fully un-readies costs
        // nothing until the room-scoped entry is needed again.
        if room_ready_players.is_empty() {
            ready_map.remove(room_id);
        }
        tracing::debug!(%room_id, %player_id, "Dropped stale readiness for a new membership");
    }

    async fn ready_player_room_ids(&self) -> Vec<RoomId> {
        // Snapshot keys without holding the lock across any caller `.await`.
        self.ready_players.read().await.keys().copied().collect()
    }
}

impl InMemoryRoomOperationCoordinator {
    async fn prepare_authority_request(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
    ) -> Result<(RoomEventMutationGuard, RoomMemberRouteLease)> {
        let mutation_guard = self.coordinator.lock_room_event_mutation(room_id).await;
        let route_lease = self
            .coordinator
            .lease_room_member_route(room_id, player_id)
            .await?;
        Ok((mutation_guard, route_lease))
    }

    /// Stop waiting on a closing socket until the request enters the owned transaction.
    pub(crate) async fn handle_socket_authority_request(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        become_authority: bool,
        close: &ConnectionCloseSignal,
    ) -> Result<Option<AuthorityOutcome>> {
        let Some(admission) = close
            .while_open(self.prepare_authority_request(room_id, player_id))
            .await
        else {
            return Ok(None);
        };
        // The optimistic poll can finish as close is requested. Order admission
        // against close after both guards are available and before storage can change.
        let Some(admission) = close.commit_if_open(|| admission) else {
            return Ok(None);
        };
        self.complete_authority_request(
            room_id,
            player_id,
            become_authority,
            admission?,
            Some(close.clone()),
        )
        .await
        .map(Some)
    }

    async fn complete_authority_request(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        become_authority: bool,
        (mutation_guard, route_lease): (RoomEventMutationGuard, RoomMemberRouteLease),
        source_close: Option<ConnectionCloseSignal>,
    ) -> Result<AuthorityOutcome> {
        // From the first durable mutation onward this owned task retains the
        // room mutation guard. Dropping the caller only detaches its join
        // handle; the database result still reaches the synchronous FIFO enqueue.
        let coordinator = self.clone();
        let room_id = *room_id;
        let player_id = *player_id;
        let transaction = tokio::spawn(async move {
            tracing::info!(%room_id, %player_id, %become_authority, "InMemory: Processing authority request");

            let authority_result = if route_lease.is_routed.unwrap_or(true) {
                coordinator
                    .database
                    .request_room_authority(&room_id, &player_id, become_authority)
                    .await
            } else {
                Ok(AuthorityOutcome::Denied(AuthorityDenial::NotAMember))
            };
            drop(route_lease);
            let (result, response, authority_change) = match authority_result {
                Ok(outcome) => {
                    // The single site that turns a storage decision into the
                    // client's `AuthorityResponse`. Both fields come from the
                    // same typed denial, so the code can never contradict the
                    // reason, and a losing claimant is told it lost a contest
                    // (`AUTHORITY_CONFLICT`) rather than that it lacks
                    // permission.
                    let denial = outcome.denial();
                    let response = crate::protocol::ServerMessage::AuthorityResponse {
                        granted: outcome.granted(),
                        reason: denial.map(|denial| denial.reason().to_string()),
                        error_code: denial.map(AuthorityDenial::error_code),
                    };
                    let authority_change = outcome.granted().then_some(if become_authority {
                        Some(player_id)
                    } else {
                        None
                    });
                    if outcome.granted() {
                        tracing::info!(%room_id, %player_id, %become_authority, "Authority request granted (in-memory)");
                    } else {
                        tracing::info!(%room_id, %player_id, %become_authority, ?denial, "Authority request denied (in-memory)");
                    }

                    (outcome, response, authority_change)
                }
                Err(e) => {
                    tracing::error!(%room_id, %player_id, %become_authority, "Authority request failed: {}", e);
                    let denial = AuthorityDenial::StorageError;
                    (
                        AuthorityOutcome::Denied(denial),
                        crate::protocol::ServerMessage::AuthorityResponse {
                            granted: false,
                            reason: Some(denial.reason().to_string()),
                            error_code: Some(denial.error_code()),
                        },
                        None,
                    )
                }
            };
            let delivery = if let Some(authority_player) = authority_change {
                coordinator
                    .enqueue_authority_result(
                        &room_id,
                        player_id,
                        response,
                        authority_player,
                        mutation_guard,
                        source_close,
                    )
                    .await
                    .map(|_| ())
            } else {
                drop(mutation_guard);
                match source_close.as_ref() {
                    Some(close) => {
                        Box::pin(send_authority_response(
                            coordinator.coordinator.as_ref(),
                            &player_id,
                            response,
                            close,
                        ))
                        .await
                    }
                    None => {
                        coordinator
                            .coordinator
                            .send_to_player(&player_id, Arc::new(response))
                            .await
                    }
                }
            };
            if let Err(error) = delivery {
                tracing::error!(%room_id, %player_id, %error, "Failed to emit authority result");
            }
            result
        });

        transaction
            .await
            .map_err(|error| anyhow::anyhow!("Owned authority request task failed: {error}"))
    }

    /// Evaluate and publish a start while holding the room mutation gate.
    pub(crate) async fn start_game_under_room_gate(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        build_publication: StartGamePublicationBuilder,
        room_guard: RoomEventMutationGuard,
    ) -> Result<StartGameOutcome> {
        let mut mutation_guard = Some(room_guard);

        // Captured under the lock for the post-release broadcast.
        let mut relay_type_for_broadcast: Option<String> = None;
        let mut lobby_state_for_finalize = None;
        let mut members_for_finalize = None;
        let result = async {
            let room = match self.database.get_room_start_snapshot(room_id).await {
                Ok(Some(room)) => room,
                Ok(None) => return Err(anyhow::anyhow!("Room not found")),
                Err(e) => return Err(anyhow::anyhow!("Failed to get room: {e}")),
            };
            relay_type_for_broadcast = Some(room.relay_type);
            lobby_state_for_finalize = Some(room.lobby_state.clone());

            // Already started: a finalized room cannot be started again.
            if room.lobby_state == crate::protocol::LobbyState::Finalized {
                return Ok(StartGameOutcome::AlreadyStarted);
            }

            // Authorization: a designated authority may start; otherwise any
            // member may. The sender is already known to be in this room.
            if let Some(authority) = room.authority_player {
                if authority != *player_id {
                    return Ok(StartGameOutcome::Forbidden);
                }
            }

            let member_ids = self
                .database
                .get_room_player_ids(room_id)
                .await
                .map_err(|error| error.context("failed to load room membership for game start"))?;
            let routed = self
                .coordinator
                .routed_player_ids(room_id)
                .await?
                .map(|mut ids| {
                    ids.sort_unstable();
                    ids
                });
            let mut member_ids: Vec<_> = member_ids
                .into_iter()
                .filter(|id| {
                    routed
                        .as_ref()
                        .is_none_or(|routed| routed.binary_search(id).is_ok())
                })
                .collect();

            if !member_ids.contains(player_id) {
                return Ok(StartGameOutcome::Forbidden);
            }

            let ready_map = self.ready_players.read().await;
            let ready_set = ready_map.get(room_id);
            let all_ready = !member_ids.is_empty()
                && member_ids
                    .iter()
                    .all(|id| ready_set.is_some_and(|set| set.contains(id)));
            drop(ready_map);

            if !all_ready {
                return Ok(StartGameOutcome::NotReady);
            }

            let mut room_players = self
                .database
                .get_room_players(room_id)
                .await
                .map_err(|error| error.context("failed to load room membership for game start"))?;
            room_players.retain(|player| {
                routed
                    .as_ref()
                    .is_none_or(|routed| routed.binary_search(&player.id).is_ok())
            });
            member_ids.sort_unstable();
            if room_players.len() != member_ids.len()
                || room_players
                    .iter()
                    .any(|player| member_ids.binary_search(&player.id).is_err())
            {
                anyhow::bail!("room membership changed while preparing game start");
            }
            members_for_finalize = Some(member_ids);

            Ok(StartGameOutcome::Started(FinalizedRoom {
                game_name: room.game_name,
                authority_player: room.authority_player,
                members: room_players,
            }))
        }
        .await;

        let completion = if let Ok(StartGameOutcome::Started(finalized)) = &result {
            let Some(lobby_state) = lobby_state_for_finalize.take() else {
                drop(mutation_guard);
                anyhow::bail!("start candidate omitted its pre-finalization lobby state");
            };
            let Some(start_guard) = mutation_guard.take() else {
                anyhow::bail!("start mutation guard was unavailable before publication");
            };
            let relay_type = relay_type_for_broadcast.take().unwrap_or_default();
            let peer_connections =
                PeerConnectionInfo::from_players(&finalized.members, &relay_type);
            let game_start_message =
                Arc::new(crate::protocol::ServerMessage::GameStarting { peer_connections });
            let Some(expected_members) = members_for_finalize.take() else {
                anyhow::bail!("start candidate omitted its checked member identities");
            };
            let finalize_expectation = crate::database::FinalizeRoomGameExpectation {
                members: expected_members.clone(),
                authority_player: finalized.authority_player,
                lobby_state,
            };
            let public_game_start_message = Arc::clone(&game_start_message);
            let publication = build_publication(finalized, game_start_message);
            let coordinator = Arc::clone(&self.coordinator);
            let database = Arc::clone(&self.database);
            let ready_players = Arc::clone(&self.ready_players);
            let finalize_room_id = *room_id;
            Some(self.coordinator.enqueue_room_event(
                start_guard,
                Box::new(move || {
                    Box::pin(async move {
                        let StartGamePublication {
                            recipient_messages,
                            after_game_starting,
                        } = publication;
                        let outcome = coordinator
                            .commit_room_messages_if_members_with_hook(
                                &finalize_room_id,
                                &expected_members,
                                recipient_messages,
                                vec![public_game_start_message],
                                Box::new(move || {
                                    Box::pin(async move {
                                        match database
                                            .finalize_room_game(
                                                &finalize_room_id,
                                                &finalize_expectation,
                                            )
                                            .await?
                                        {
                                            crate::database::FinalizeRoomGameOutcome::Finalized => Ok(true),
                                            crate::database::FinalizeRoomGameOutcome::AlreadyFinalized => {
                                                Ok(false)
                                            }
                                            crate::database::FinalizeRoomGameOutcome::SnapshotChanged => {
                                                Err(RosterChanged.into())
                                            }
                                        }
                                    })
                                }),
                                Box::new(move |_failed_phase_zero| {
                                    after_game_starting();
                                    true
                                }),
                            )
                            .await?;
                        match outcome {
                            RoomMessageTransactionOutcome::Committed => {
                                ready_players.write().await.remove(&finalize_room_id);
                                Ok(true)
                            }
                            RoomMessageTransactionOutcome::CommittedDegraded {
                                failed_frames,
                            } => {
                                // The durable CAS won. A socket closed during
                                // that async hook, but healthy recipients were
                                // still attempted phase-by-phase and sticky
                                // session state was published. Finalization is
                                // authoritative, so ready state must not linger.
                                ready_players.write().await.remove(&finalize_room_id);
                                tracing::warn!(
                                    room_id = %finalize_room_id,
                                    failed_frames,
                                    "Game start committed with degraded frame delivery"
                                );
                                Ok(true)
                            }
                            RoomMessageTransactionOutcome::HookRejected => {
                                // Another coordinator won the durable start CAS.
                                // Its publication owns delivery, but this node's
                                // local ready snapshot is equally obsolete.
                                ready_players.write().await.remove(&finalize_room_id);
                                Ok(false)
                            }
                            RoomMessageTransactionOutcome::RoutingChanged => {
                                Err(RosterChanged.into())
                            }
                        }
                    })
                }),
            ))
        } else {
            None
        };

        // Before awaiting any backpressured delivery: on the start path the
        // detached FIFO job owns the local mutation guard through persistence
        // and broadcast.
        if let Ok(StartGameOutcome::Started(_finalized)) = &result {
            let Some(completion) = completion else {
                anyhow::bail!("successful game start did not enqueue its publication");
            };
            let committed = completion.await?;
            if !committed {
                return Ok(StartGameOutcome::AlreadyStarted);
            }

            tracing::info!(%room_id, %player_id, "Game started via explicit StartGame (in-memory)");
        }
        drop(mutation_guard);

        result
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "room_coordinator_tests.rs"]
mod tests;
