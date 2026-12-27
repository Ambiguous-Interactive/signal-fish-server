use super::connection_manager::RoomPreparationRefusal;
use super::{
    ClientLifecycle, EnhancedGameServer, MaxPlayersPerApplicationExceededError,
    MaxRoomsExceededError, MaxRoomsPerApplicationExceededError, MaxRoomsPerGameExceededError,
    PendingApplicationClaimRollback,
};
use crate::coordination::{
    ConnectionCloseSignal, RoomEventMutationGuard, RoomOperationCoordinatorTrait,
};
use crate::database::{CreateRoomError, PendingRoomCreation};
use crate::distributed::{LeaseRenewalGuard, LockHandle};
use crate::protocol::validation;
use crate::protocol::{
    ErrorCode, LobbyState, PlayerId, PlayerInfo, RelayTransport, Room, RoomId, RoomJoinedPayload,
    RoomPasswordCredential, ServerMessage,
};
use futures_util::FutureExt;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;

/// Committed departure evidence retained on the physical unregistering socket.
#[derive(Debug)]
pub(super) struct UnregisterDeparture {
    pub(super) room_id: RoomId,
    was_authority: AtomicBool,
    terminal_tail: std::sync::Mutex<Option<(u32, u64)>>,
    player_left_committed: Arc<AtomicBool>,
    authority_committed: Arc<AtomicBool>,
}

impl UnregisterDeparture {
    pub(super) fn new(room_id: RoomId) -> Self {
        Self {
            room_id,
            was_authority: AtomicBool::new(false),
            terminal_tail: std::sync::Mutex::new(None),
            player_left_committed: Arc::new(AtomicBool::new(false)),
            authority_committed: Arc::new(AtomicBool::new(false)),
        }
    }

    fn terminal_tail(&self) -> Option<(u32, u64)> {
        *self
            .terminal_tail
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn retain_terminal_tail(&self, tail: (u32, u64)) -> bool {
        let mut retained = self
            .terminal_tail
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if retained.is_some() {
            return false;
        }
        *retained = Some(tail);
        true
    }

    pub(super) fn finished(&self) -> bool {
        self.player_left_committed.load(Ordering::Acquire)
            && (!self.was_authority.load(Ordering::Acquire)
                || self.authority_committed.load(Ordering::Acquire))
    }
}

pub(super) const ROOM_JOIN_LOCK_TTL: Duration = Duration::from_secs(10);
const APPLICATION_ROOM_CAP_LOCK_TTL: Duration = Duration::from_secs(10);
const GAME_ROOM_CAP_LOCK_TTL: Duration = Duration::from_secs(10);
const SERVER_ROOM_CAP_LOCK_TTL: Duration = Duration::from_secs(10);
const GENERATED_ROOM_CODE_MAX_ATTEMPTS: u8 = 8;

enum LeaveRoomAdmission<'a> {
    Acquire(Option<&'a ConnectionCloseSignal>),
    Held(RoomId, RoomEventMutationGuard),
}

#[derive(Clone, Copy)]
enum RoomAdmissionIntent {
    /// A client-supplied code: join when it resolves, otherwise create the
    /// room under that code (the legacy create-on-join contract).
    ExistingOrCreate,
    /// Internal generated-code creation: an occupied code is a collision,
    /// never a join.
    CreateOnly,
    /// Directory-style join (issue #625): the code must resolve to an
    /// existing, visible room. A miss is [`JoinRoomError::RoomNotFound`]
    /// and never creates a room.
    JoinOnly,
}

#[derive(Clone)]
enum RoomAdmissionKind {
    Existing {
        application_claim_rollback: Option<PendingApplicationClaimRollback>,
    },
    Created {
        application_claim_rollback: Option<PendingApplicationClaimRollback>,
        /// Held through the first response commit. Storage uses a weak copy to
        /// distinguish an interrupted creator from one still working.
        creation_owner: PendingRoomCreation,
    },
}

#[derive(Clone, Default)]
struct JoinPanicRecovery {
    room_id: Option<RoomId>,
    publication_room: Option<Arc<Room>>,
    epoch: Option<u32>,
    admission_kind: Option<RoomAdmissionKind>,
    room_event_guard: Option<RoomEventMutationGuard>,
    creation_lock: Option<Arc<std::sync::Mutex<Option<LeaseRenewalGuard>>>>,
}

impl RoomAdmissionKind {
    fn application_claim_rollback(&self) -> Option<&PendingApplicationClaimRollback> {
        match self {
            Self::Existing {
                application_claim_rollback,
            }
            | Self::Created {
                application_claim_rollback,
                ..
            } => application_claim_rollback.as_ref(),
        }
    }
}

/// Typed failure of [`EnhancedGameServer::join_room_with_coordination`], so the
/// handler classifies each cause to the correct client [`ErrorCode`] by an
/// exhaustive, compiler-checked `match` — never by inspecting an error string or
/// downcasting (the fragile shape that let a "room is full" rejection
/// masquerade as the generic `ROOM_CREATION_FAILED`).
///
/// Mirrors [`crate::coordination::PlayerReadyError`]: a *business* rejection
/// gets its own specific code (`RoomFull`, `MaxRoomsPerGameExceeded`); every
/// other failure — storage, lock, name validation, broadcast — is an
/// infrastructure fault that surfaces as the generic `RoomCreationFailed`.
/// Because [`Self::error_code`] is exhaustive, adding a new business rejection
/// forces a new arm to compile, so the class of "a distinct failure silently
/// collapses into the catch-all code" cannot reappear unnoticed.
#[derive(Debug, Error)]
pub(super) enum JoinRoomError {
    /// The room is at capacity — a business rejection (→ `ROOM_FULL`).
    #[error("Room is full")]
    RoomFull,
    /// The room already finalized a non-relay session whose sticky
    /// topology/transport pair the joiner did not negotiate — a business
    /// rejection (→ `ROOM_SESSION_INCOMPATIBLE`). Admitting the joiner would
    /// silently split the room's data path (issue #421).
    #[error("Room is running a session this connection's capabilities do not cover")]
    SessionIncompatible,
    /// The per-game room cap is reached — a business rejection
    /// (→ `MAX_ROOMS_PER_GAME_EXCEEDED`).
    #[error(transparent)]
    MaxRoomsPerGameExceeded(#[from] MaxRoomsPerGameExceededError),
    /// The accepted app label's cross-game room quota is reached. This
    /// uses the existing v2 room-cap wire code for backward compatibility.
    #[error(transparent)]
    MaxRoomsPerApplicationExceeded(#[from] MaxRoomsPerApplicationExceededError),
    /// The server-wide room ceiling (all game names) is reached. This
    /// uses the existing v2 room-cap wire code for backward compatibility.
    #[error(transparent)]
    MaxRoomsExceeded(#[from] MaxRoomsExceededError),
    /// A creator requested a capacity above its configured application cap.
    #[error(transparent)]
    MaxPlayersPerApplicationExceeded(#[from] MaxPlayersPerApplicationExceededError),
    /// The room is absent, belongs to another accepted app label, or a
    /// `join_only` join (issue #625) named a code that does not resolve.
    /// All cases intentionally share one non-enumerating wire outcome.
    #[error("Room not found")]
    RoomNotFound,
    /// The room is password-protected and the join presented no password or
    /// the wrong one — a business rejection (→ `PASSWORD_REQUIRED`,
    /// issue #525). The two cases share one non-enumerating outcome.
    #[error("Room requires the join password set by its authority")]
    PasswordRequired,
    /// The joining player id is on the room's authority ban list — a
    /// business rejection (→ `BANNED`, issue #525).
    #[error("Player is banned from this room")]
    Banned,
    /// The server is draining for shutdown and must not create new rooms
    /// (→ `SERVER_DRAINING`).
    #[error("Server is draining for shutdown")]
    ServerDraining,
    /// The physical socket closed before admission. There is no wire reply.
    #[error("Connection closed before room admission")]
    ConnectionClosed,
    /// An automatic room-code candidate was already occupied. This never
    /// reaches the client directly; the bounded create loop consumes it.
    #[error("Generated room code collision")]
    RoomCodeCollision,
    /// Every automatic room-code candidate in the bounded budget collided.
    #[error("Unable to allocate a unique generated room code after {attempts} attempts")]
    RoomCodeRetryExhausted { attempts: u8 },
    /// Any other failure — storage, lock, name validation, broadcast — an
    /// infrastructure fault that must NOT masquerade as a specific business
    /// rejection (→ `ROOM_CREATION_FAILED`).
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl JoinRoomError {
    /// The client-facing [`ErrorCode`] when this failure needs a reply.
    /// The exhaustive match requires an explicit decision for every variant.
    fn error_code(&self) -> Option<ErrorCode> {
        Some(match self {
            Self::RoomFull => ErrorCode::RoomFull,
            Self::SessionIncompatible => ErrorCode::RoomSessionIncompatible,
            Self::MaxRoomsPerGameExceeded(_) => ErrorCode::MaxRoomsPerGameExceeded,
            Self::MaxRoomsPerApplicationExceeded(_) => ErrorCode::MaxRoomsPerGameExceeded,
            Self::MaxRoomsExceeded(_) => ErrorCode::MaxRoomsPerGameExceeded,
            Self::MaxPlayersPerApplicationExceeded(_) => ErrorCode::InvalidMaxPlayers,
            Self::RoomNotFound => ErrorCode::RoomNotFound,
            Self::PasswordRequired => ErrorCode::PasswordRequired,
            Self::Banned => ErrorCode::Banned,
            Self::ServerDraining => ErrorCode::ServerDraining,
            Self::ConnectionClosed => return None,
            Self::RoomCodeCollision | Self::RoomCodeRetryExhausted { .. } => {
                ErrorCode::RoomCreationFailed
            }
            Self::Internal(_) => ErrorCode::RoomCreationFailed,
        })
    }
}

impl EnhancedGameServer {
    /// Repair a delivered join while the caller retains the actor lifecycle
    /// guard across its unwind boundary.
    async fn repair_panicked_join_publication_locked(
        self: &Arc<Self>,
        player_id: PlayerId,
        room: Arc<Room>,
        epoch: u32,
        _room_event_guard: RoomEventMutationGuard,
    ) {
        let room_id = room.id;
        let Some(stamp) = self
            .connection_manager
            .current_relay_stamp_in_room(&player_id, &room_id)
            .filter(|stamp| stamp.epoch == epoch)
        else {
            return;
        };
        // Keep subsequent room events behind the missing opening until the
        // fallback is committed. The teardown spawned below also waits for the
        // lifecycle guard, so its PlayerLeft cannot overtake it.
        let Some(mut player) = room.players.get(&player_id).cloned() else {
            return;
        };
        // A v3 snapshot carries the epoch and relay tail together.
        player.epoch = Some(epoch);
        player.seq = Some(stamp.seq);
        player.sender_index = Some(stamp.sender_index);
        if self.protocol_config().enable_game_data_codecs {
            self.connection_manager
                .fill_player_codec_profile(&mut player);
        }
        let opening = Arc::new(ServerMessage::PlayerJoined {
            player: player.clone(),
        });
        self.terminate_room_generation_after_publication_failure(
            player_id,
            room_id,
            epoch,
            player,
            room.authority_player == Some(player_id),
            "join_panic",
        )
        .await;
        if let Err(error) = self
            .publish_join_lifecycle_fallback(room_id, player_id, opening)
            .await
        {
            tracing::error!(%player_id, %room_id, %error, "Failed to repair join lifecycle after panic");
        }
    }

    async fn rollback_unpublished_player_admission(
        &self,
        room_id: RoomId,
        player_id: PlayerId,
        admission_kind: RoomAdmissionKind,
        reason: &'static str,
    ) {
        if let RoomAdmissionKind::Created { creation_owner, .. } = &admission_kind {
            creation_owner.record_creator_left();
            // Publication may have committed before its response was lost.
            // Retain discovery and admission refusal before any adapter call.
            self.pending_creation_rollbacks.insert(room_id, player_id);
        }
        let created_room_is_still_exclusive = if matches!(
            admission_kind,
            RoomAdmissionKind::Created { .. }
        ) {
            match self.database.get_room_by_id(&room_id).await {
                Ok(Some(room)) => room.players.len() == 1 && room.players.contains_key(&player_id),
                Ok(None) => false,
                Err(error) => {
                    tracing::error!(%player_id, %room_id, %error, reason, "Failed to verify unpublished room before rollback; marking it for deletion");
                    if let Err(mark_error) = self.database.abandon_room(&room_id, &player_id).await
                    {
                        tracing::error!(%player_id, %room_id, %mark_error, "Failed to mark unreadable unpublished room for deletion");
                    }
                    false
                }
            }
        } else {
            false
        };
        if created_room_is_still_exclusive {
            match self.database.delete_room(&room_id).await {
                Ok(deleted) => {
                    if deleted {
                        self.metrics.add_rooms_deleted(1);
                    }
                    self.room_applications.remove(&room_id);
                    self.pending_creation_rollbacks.remove(&room_id);
                    let _ = self.room_coordinator.clear_ready_players(&room_id).await;
                    return;
                }
                Err(error) => {
                    tracing::error!(%player_id, %room_id, %error, reason, "Failed to roll back unpublished room creation; falling back to durable player detach");
                    if let Err(mark_error) = self.database.abandon_room(&room_id, &player_id).await
                    {
                        tracing::error!(%player_id, %room_id, %mark_error, "Failed to mark unpublished room for deletion");
                    }
                }
            }
        }

        let application_claim_rollback = admission_kind.application_claim_rollback().cloned();
        let admission_removed = match self
            .database
            .remove_player_from_room(&room_id, &player_id)
            .await
        {
            Ok(_) => {
                self.pending_durable_player_detaches
                    .remove(&(room_id, player_id));
                true
            }
            Err(error) => {
                self.pending_durable_player_detaches
                    .insert((room_id, player_id), application_claim_rollback.clone());
                tracing::error!(%player_id, %room_id, %error, reason, "Failed to roll back unpublished room admission; queued durable detach retry");
                false
            }
        };
        if admission_removed {
            if let Some(rollback) = application_claim_rollback {
                if let Err(error) = self
                    .rollback_room_application_claim_if_unchanged(&room_id, &rollback)
                    .await
                {
                    self.pending_durable_player_detaches
                        .insert((room_id, player_id), Some(rollback));
                    tracing::error!(%player_id, %room_id, %error, reason, "Failed to roll back unpublished room ownership claim; queued durable retry");
                }
            }
        }
        // Admission already moved `players_joined`, but no RoomJoined reached
        // the client. Balance that logical membership immediately; eventual
        // storage repair must not move activity metrics a second time.
        if matches!(admission_kind, RoomAdmissionKind::Existing { .. }) {
            self.metrics.increment_players_left();
        }
    }

    /// Roll back a pre-terminal join while the actor lifecycle guard remains
    /// held by the unwind supervisor. The room gate prevents a later admission
    /// from racing this prepared generation.
    async fn rollback_panicked_join_admission_locked(
        self: &Arc<Self>,
        room_id: RoomId,
        player_id: PlayerId,
        epoch: u32,
        admission_kind: RoomAdmissionKind,
        _room_event_guard: RoomEventMutationGuard,
    ) {
        if self
            .connection_manager
            .current_relay_stamp_in_room(&player_id, &room_id)
            .is_none_or(|stamp| stamp.epoch != epoch)
        {
            return;
        }
        let rollback_kind = admission_kind.clone();
        let rollback = AssertUnwindSafe(self.rollback_unpublished_player_admission(
            room_id,
            player_id,
            admission_kind,
            "join_panic",
        ))
        .catch_unwind()
        .await;
        if rollback.is_err() {
            if matches!(rollback_kind, RoomAdmissionKind::Created { .. }) {
                // Mark the failed creation for repair. Backends must implement
                // the pending lifecycle; a dropped owner also permits cleanup.
                let abandoned = AssertUnwindSafe(self.database.abandon_room(&room_id, &player_id))
                    .catch_unwind()
                    .await;
                if !matches!(abandoned, Ok(Ok(()))) {
                    tracing::error!(%player_id, %room_id, "Failed to mark the panicked creation for cleanup");
                }
            }
            // Adapter recovery can also unwind. Retain the durable removal
            // obligation before clearing this unpublished local generation;
            // a later retry must not inherit an assignment with no baseline.
            self.pending_durable_player_detaches.insert(
                (room_id, player_id),
                rollback_kind.application_claim_rollback().cloned(),
            );
            if matches!(rollback_kind, RoomAdmissionKind::Existing { .. }) {
                self.metrics.increment_players_left();
            }
            tracing::error!(%player_id, %room_id, "Join rollback panicked; retaining durable detach for retry");
        }
        self.discard_pre_issued_reconnection_token(&player_id).await;
        self.connection_manager
            .rollback_prepared_room_assignment(&player_id, room_id, epoch);
    }

    /// Join a room under process-local coordination.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_join_room(
        self: &Arc<Self>,
        player_id: &PlayerId,
        game_name: String,
        room_code: Option<String>,
        player_name: String,
        max_players: Option<u8>,
        supports_authority: Option<bool>,
        relay_transport: Option<RelayTransport>,
        password: Option<String>,
        join_only: Option<bool>,
    ) {
        self.handle_join_room_operation(
            player_id,
            None,
            game_name,
            room_code,
            player_name,
            max_players,
            supports_authority,
            relay_transport,
            password,
            join_only,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_join_room_operation(
        self: &Arc<Self>,
        player_id: &PlayerId,
        operation_id: Option<crate::protocol::RoomOperationId>,
        game_name: String,
        room_code: Option<String>,
        player_name: String,
        max_players: Option<u8>,
        supports_authority: Option<bool>,
        relay_transport: Option<RelayTransport>,
        password: Option<String>,
        join_only: Option<bool>,
    ) {
        self.handle_join_room_operation_from_lifecycle(
            player_id,
            operation_id,
            game_name,
            room_code,
            player_name,
            max_players,
            supports_authority,
            relay_transport,
            password,
            join_only,
            None,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_join_room_operation_from_lifecycle(
        self: &Arc<Self>,
        player_id: &PlayerId,
        operation_id: Option<crate::protocol::RoomOperationId>,
        game_name: String,
        room_code: Option<String>,
        player_name: String,
        max_players: Option<u8>,
        supports_authority: Option<bool>,
        relay_transport: Option<RelayTransport>,
        password: Option<String>,
        join_only: Option<bool>,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
        let server = Arc::clone(self);
        let player_id = *player_id;
        let terminal_response_committed = Arc::new(AtomicBool::new(false));
        let terminal_response_committed_in_task = Arc::clone(&terminal_response_committed);
        let lifecycle_finalized = Arc::new(AtomicBool::new(false));
        let lifecycle_finalized_in_task = Arc::clone(&lifecycle_finalized);
        let panic_recovery = Arc::new(std::sync::Mutex::new(JoinPanicRecovery::default()));
        let panic_recovery_in_task = Arc::clone(&panic_recovery);
        let task = tokio::spawn(async move {
            let socket_dispatched = source_lifecycle.is_some();
            let Some(lifecycle) =
                source_lifecycle.or_else(|| server.connection_manager.client_lifecycle(&player_id))
            else {
                return;
            };
            let lock_lifecycle = Arc::clone(&lifecycle).lock_owned();
            let (source_close, _lifecycle_guard) = if socket_dispatched {
                let Some(close) = server
                    .connection_manager
                    .close_signal_for_lifecycle(&player_id, &lifecycle)
                else {
                    return;
                };
                let Some(guard) = close.while_open(lock_lifecycle).await else {
                    return;
                };
                if close.requested_reason().is_some() {
                    return;
                }
                (Some(close), guard)
            } else {
                (None, lock_lifecycle.await)
            };
            if lifecycle.player_id() != player_id
                || !server
                    .connection_manager
                    .lifecycle_matches(&player_id, &lifecycle)
            {
                return;
            }
            let outcome = AssertUnwindSafe(Arc::clone(&server).handle_join_room_owned(
                player_id,
                game_name,
                room_code,
                player_name,
                max_players,
                supports_authority,
                relay_transport,
                password,
                join_only,
                operation_id,
                source_close.as_ref(),
                terminal_response_committed_in_task,
                lifecycle_finalized_in_task,
                panic_recovery_in_task,
                socket_dispatched,
            ))
            .catch_unwind()
            .await;
            if outcome.is_err() {
                tracing::error!(%player_id, "Owned room join transaction panicked");
                if terminal_response_committed.load(Ordering::Acquire) {
                    if !lifecycle_finalized.load(Ordering::Acquire) {
                        let recovery = panic_recovery
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .clone();
                        if let (Some(room), Some(epoch), Some(room_event_guard)) = (
                            recovery.publication_room,
                            recovery.epoch,
                            recovery.room_event_guard,
                        ) {
                            server
                                .repair_panicked_join_publication_locked(
                                    player_id,
                                    room,
                                    epoch,
                                    room_event_guard,
                                )
                                .await;
                        }
                    }
                } else {
                    let recovery = panic_recovery
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone();
                    if let (
                        Some(room_id),
                        Some(epoch),
                        Some(admission_kind),
                        Some(room_event_guard),
                    ) = (
                        recovery.room_id,
                        recovery.epoch,
                        recovery.admission_kind,
                        recovery.room_event_guard,
                    ) {
                        server
                            .rollback_panicked_join_admission_locked(
                                room_id,
                                player_id,
                                epoch,
                                admission_kind,
                                room_event_guard,
                            )
                            .await;
                    }
                    server
                        .send_unexpected_room_operation_failure(
                            player_id,
                            operation_id,
                            "Room join failed unexpectedly",
                        )
                        .await;
                }
                let creation_lock = panic_recovery
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .creation_lock
                    .clone();
                if let Some(creation_lock) = creation_lock {
                    server.release_join_creation_lock(&creation_lock).await;
                }
            }
        });
        if let Err(error) = task.await {
            tracing::error!(%player_id, %error, "Owned room join transaction failed");
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_join_room_owned(
        self: Arc<Self>,
        player_id: PlayerId,
        game_name: String,
        room_code: Option<String>,
        player_name: String,
        max_players: Option<u8>,
        supports_authority: Option<bool>,
        _relay_transport: Option<RelayTransport>,
        password: Option<String>,
        join_only: Option<bool>,
        operation_id: Option<crate::protocol::RoomOperationId>,
        source_close: Option<&ConnectionCloseSignal>,
        terminal_response_committed: Arc<AtomicBool>,
        lifecycle_finalized: Arc<AtomicBool>,
        panic_recovery: Arc<std::sync::Mutex<JoinPanicRecovery>>,
        refresh_activity_on_accept: bool,
    ) {
        #[cfg(test)]
        self.trigger_owned_room_operation_panic_for_test(
            super::OwnedRoomOperationPanicPoint::JoinBeforeTerminal,
        );
        let player_id = &player_id;
        let requested_room_code = room_code.clone();
        let room_join_span = tracing::info_span!(
            "room.join",
            player_id = %player_id,
            // Recorded before charset validation runs, so both client-chosen
            // fields are Debug-escaped: a raw `%` field would let a newline or
            // ANSI escape in an invalid game name / room code forge log lines.
            game_name = ?game_name,
            requested_room_code = tracing::field::debug(
                requested_room_code.as_deref().unwrap_or("auto")
            ),
            room_code = tracing::field::Empty,
            room_id = tracing::field::Empty,
            instance_id = %self.instance_id,
            is_room_creation = room_code.is_none()
        );

        let is_room_creation = room_code.is_none();
        let join_only = join_only.unwrap_or(false);

        // A join-only join never creates (issue #625), so the drain
        // fast-path for room creation does not apply: an unknown code gets
        // its truthful `ROOM_NOT_FOUND` from the admission lookup instead of
        // the drain-specific refusal. Existing-room joins stay admitted
        // during drain, and a join-only join is exactly that class. A
        // join-only miss replies through the ordinary failure path, so only
        // its own join task can wait on a full queue; the create-while-
        // draining rejection stays non-blocking (`try_send`) because a
        // draining server must not park join tasks on full queues.
        if !join_only
            && self
                .join_would_create_room_while_draining(&game_name, room_code.as_deref())
                .await
        {
            self.reject_join_for_shutdown_drain(player_id, operation_id)
                .await;
            return;
        }

        // Rate limiting check. A `join_only` join states join intent even
        // when it is malformed (no code), so it always spends the join
        // bucket, never the creation bucket (issue #625).
        let rate_limit_result = if is_room_creation && !join_only {
            self.rate_limiter.check_room_creation(player_id).await
        } else {
            self.rate_limiter.check_join_attempt(player_id).await
        };

        if let Err(rate_limit_error) = rate_limit_result {
            if let Err(e) = self
                .send_join_failure_to_player(
                    player_id,
                    rate_limit_error.to_string(),
                    Some(crate::protocol::ErrorCode::RateLimitExceeded),
                    operation_id,
                )
                .await
            {
                tracing::error!(%player_id, "Failed to send rate limit error: {}", e);
            }
            return;
        }

        // Validate inputs
        if let Err(reason) =
            validation::validate_game_name_with_config(&game_name, &self.protocol_config)
        {
            let _ = self
                .send_join_failure_to_player(
                    player_id,
                    reason,
                    Some(crate::protocol::ErrorCode::InvalidGameName),
                    operation_id,
                )
                .await;
            return;
        }

        if let Err(reason) =
            validation::validate_player_name_with_config(&player_name, &self.protocol_config)
        {
            let _ = self
                .send_join_failure_to_player(
                    player_id,
                    reason,
                    Some(crate::protocol::ErrorCode::InvalidPlayerName),
                    operation_id,
                )
                .await;
            return;
        }

        let max_players = max_players.unwrap_or(self.config.default_max_players);
        if let Err(reason) =
            validation::validate_max_players_with_config(max_players, &self.protocol_config)
        {
            let _ = self
                .send_join_failure_to_player(
                    player_id,
                    reason,
                    Some(crate::protocol::ErrorCode::InvalidMaxPlayers),
                    operation_id,
                )
                .await;
            return;
        }

        // Collision-safe admission shape (issue #625): `join_only` states the
        // intent to enter an existing room. Omitting the code requests
        // creation, which contradicts that intent, so the malformed request
        // is refused instead of silently reinterpreted as a create.
        if join_only && room_code.is_none() {
            let _ = self
                .send_join_failure_to_player(
                    player_id,
                    "join_only requires an explicit room_code".to_string(),
                    Some(crate::protocol::ErrorCode::InvalidInput),
                    operation_id,
                )
                .await;
            return;
        }

        // Join-password shape check (issue #525): an empty or oversized
        // password is a malformed request, rejected before any admission
        // work. The per-room policy check itself happens later, against
        // fresh room state inside the join critical section.
        if let Some(password) = password.as_deref() {
            if !Room::is_valid_room_password(Some(password)) {
                let _ = self
                    .send_join_failure_to_player(
                        player_id,
                        format!(
                            "Join password must be non-empty and at most {} bytes",
                            crate::protocol::MAX_ROOM_PASSWORD_LENGTH
                        ),
                        Some(crate::protocol::ErrorCode::InvalidInput),
                        operation_id,
                    )
                    .await;
                return;
            }
        }
        let join_password = password.as_deref();

        let supports_authority = supports_authority.unwrap_or(true);

        // One physical connection has exactly one room role. Spectator
        // membership lives outside ConnectionManager, so check both registries
        // before any seated-room mutation or delivery-generation advance.
        let is_spectating = self.spectator_service.is_spectating(player_id);
        if self.get_client_room(player_id).await.is_some() || is_spectating {
            let _ = self
                .send_join_failure_to_player(
                    player_id,
                    if is_spectating {
                        "Already participating in a room as a spectator".to_string()
                    } else {
                        "Already in a room".to_string()
                    },
                    Some(crate::protocol::ErrorCode::AlreadyInRoom),
                    operation_id,
                )
                .await;
            return;
        }

        let room_join_result = match room_code {
            Some(code) => {
                if let Err(reason) =
                    validation::validate_room_code_with_config(&code, &self.protocol_config)
                {
                    let _ = self
                        .send_join_failure_to_player(
                            player_id,
                            reason,
                            Some(crate::protocol::ErrorCode::InvalidRoomCode),
                            operation_id,
                        )
                        .await;
                    return;
                }
                let room_code = code.to_uppercase();
                room_join_span.record("room_code", tracing::field::display(&room_code));
                self.join_room_with_coordination(
                    player_id,
                    &game_name,
                    &room_code,
                    &player_name,
                    max_players,
                    supports_authority,
                    if join_only {
                        RoomAdmissionIntent::JoinOnly
                    } else {
                        RoomAdmissionIntent::ExistingOrCreate
                    },
                    join_password,
                    source_close,
                )
                .await
            }
            None => {
                self.create_room_with_generated_code(
                    player_id,
                    &game_name,
                    &player_name,
                    max_players,
                    supports_authority,
                    join_password,
                    source_close,
                )
                .await
            }
        };

        match room_join_result {
            Ok((room, room_event_guard, admission_kind, creation_lock)) => {
                let creation_lock = Arc::new(std::sync::Mutex::new(creation_lock));
                room_join_span.record("room_code", tracing::field::display(&room.code));
                room_join_span.record("room_id", tracing::field::display(room.id));
                let (delivery, membership_stamp) = match self
                    .connection_manager
                    .prepare_client_to_room(player_id, room.id)
                {
                    Ok(prepared) => prepared,
                    Err(refusal) => {
                        let exhausted = refusal == RoomPreparationRefusal::SenderIndexesExhausted;
                        self.rollback_unpublished_player_admission(
                            room.id,
                            *player_id,
                            admission_kind,
                            if exhausted {
                                "sender_indexes_exhausted"
                            } else {
                                "missing_prepared_connection"
                            },
                        )
                        .await;
                        self.release_join_creation_lock(&creation_lock).await;
                        if exhausted {
                            // The room used every compact sender index
                            // (#2049); it takes no new member while it lives.
                            let _ = self
                                .send_join_failure_to_player(
                                    player_id,
                                    "Room cannot admit a new member: it used every sender index"
                                        .to_string(),
                                    Some(crate::protocol::ErrorCode::RoomFull),
                                    operation_id,
                                )
                                .await;
                        }
                        return;
                    }
                };
                *panic_recovery
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = JoinPanicRecovery {
                    room_id: Some(room.id),
                    publication_room: None,
                    epoch: Some(membership_stamp.epoch),
                    admission_kind: Some(admission_kind.clone()),
                    room_event_guard: Some(room_event_guard.clone()),
                    creation_lock: Some(Arc::clone(&creation_lock)),
                };
                #[cfg(test)]
                self.trigger_owned_room_operation_panic_for_test(
                    super::OwnedRoomOperationPanicPoint::JoinAfterAdmission,
                );

                let recipient_is_v3 = self.connection_manager.supports_v3(player_id);
                let recipient_is_compact = recipient_is_v3
                    && self
                        .connection_manager
                        .supports_compact_game_data(player_id);
                // A codec recipient reads each member's codec profile (#2057).
                let recipient_reads_codecs = recipient_is_compact
                    && !self
                        .connection_manager
                        .game_data_codecs(player_id)
                        .is_empty();
                let server = Arc::clone(&self);
                let response_player_id = *player_id;
                let response_room_id = room.id;
                let baseline_room = Arc::new(std::sync::Mutex::new(None));
                let baseline_room_in_builder = Arc::clone(&baseline_room);
                let panic_recovery_in_builder = Arc::clone(&panic_recovery);
                let created_room = matches!(admission_kind, RoomAdmissionKind::Created { .. });
                // Creation retains its code lock through the response commit
                // and any rollback, so another instance cannot admit while
                // that response may still be canceled.
                let should_commit = || !created_room || !self.is_draining();
                let initial_delivery = self
                    .message_coordinator
                    .register_local_client_with_initial_message_async(
                        *player_id,
                        room.id,
                        delivery,
                        &should_commit,
                        created_room.then_some(self.shutdown_drain_commit_gate.as_ref()),
                        created_room.then(|| self.shutdown_drain_receiver()),
                        Box::new(move |seated_player_ids| {
                            Box::pin(async move {
                                let seated_player_ids =
                                    super::signaling::sorted_routed_player_ids(seated_player_ids);
                                let current_room = Arc::new(
                                    server
                                        .database
                                        .get_room_by_id(&response_room_id)
                                        .await
                                        .map_err(|error| {
                                            anyhow::anyhow!(
                                                "failed to fetch joined room baseline: {error}"
                                            )
                                        })?
                                        .ok_or_else(|| {
                                            anyhow::anyhow!("joined room disappeared")
                                        })?,
                                );
                                let mut current_players = server
                                    .database
                                    .get_room_players(&response_room_id)
                                    .await
                                    .map_err(|error| {
                                        anyhow::anyhow!(
                                            "failed to fetch joined player baseline: {error}"
                                        )
                                    })?;
                                current_players.retain(|player| {
                                    seated_player_ids.binary_search(&player.id).is_ok()
                                });
                                if !current_players
                                    .iter()
                                    .any(|player| player.id == response_player_id)
                                {
                                    return Err(anyhow::anyhow!(
                                        "joiner missing from routed room baseline"
                                    ));
                                }

                                let mut ready_players = super::ready_state::snapshot_ready_players(
                                    &current_room,
                                    server.room_coordinator.as_ref(),
                                )
                                .await;
                                super::ready_state::apply_snapshot_readiness(
                                    &mut current_players,
                                    &ready_players,
                                );
                                for player in &mut current_players {
                                    player.clear_connection_fields();
                                }
                                if recipient_is_v3 {
                                    current_players.retain_mut(|player| {
                                        let Some(stamp) =
                                            server.connection_manager.current_relay_stamp_in_room(
                                                &player.id,
                                                &response_room_id,
                                            )
                                        else {
                                            return false;
                                        };
                                        player.epoch = Some(stamp.epoch);
                                        player.seq = Some(stamp.seq);
                                        player.sender_index =
                                            recipient_is_compact.then_some(stamp.sender_index);
                                        true
                                    });
                                }
                                ready_players.retain(|ready_player_id| {
                                    current_players
                                        .iter()
                                        .any(|player| player.id == *ready_player_id)
                                });
                                let mut current_spectators = current_room.get_spectators();
                                if recipient_reads_codecs {
                                    server.connection_manager.fill_snapshot_codec_profiles(
                                        &mut current_players,
                                        &mut current_spectators,
                                        &response_room_id,
                                    );
                                }
                                panic_recovery_in_builder
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .publication_room = Some(Arc::clone(&current_room));
                                if server.should_retain_room_publication_snapshot() {
                                    *baseline_room_in_builder
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                        Some(Arc::clone(&current_room));
                                }

                                if created_room {
                                    server.database.publish_room(&response_room_id).await?;
                                }

                                Ok(Arc::new(
                                    (ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
                                        room_id: current_room.id,
                                        room_code: current_room.code.clone(),
                                        player_id: response_player_id,
                                        game_name: current_room.game_name.clone(),
                                        max_players: current_room.max_players,
                                        supports_authority: current_room.supports_authority,
                                        current_players,
                                        is_authority: current_room.authority_player
                                            == Some(response_player_id),
                                        lobby_state: current_room.lobby_state.clone(),
                                        ready_players,
                                        relay_type: current_room.relay_type.clone(),
                                        current_spectators,
                                        ice_servers: server.pregather_ice_servers(
                                            &current_room,
                                            &response_player_id,
                                        ),
                                        reconnection_token: server
                                            .pre_issue_reconnection_token_for(
                                                &response_player_id,
                                                current_room.id,
                                            )
                                            .await,
                                    })))
                                    .correlate_room_operation(operation_id),
                                ))
                            })
                        }),
                    )
                    .await;

                if !matches!(
                    initial_delivery,
                    Ok(crate::coordination::DeliveryOutcome::Delivered)
                ) {
                    let drain_canceled_creation = created_room
                        && self.is_draining()
                        && matches!(
                            &initial_delivery,
                            Ok(crate::coordination::DeliveryOutcome::Canceled)
                        );
                    tracing::warn!(%player_id, room_id = %room.id, ?initial_delivery, "Room join baseline could not be queued atomically");
                    self.rollback_unpublished_player_admission(
                        room.id,
                        *player_id,
                        admission_kind,
                        "undeliverable_room_join_baseline",
                    )
                    .await;
                    self.discard_pre_issued_reconnection_token(player_id).await;
                    self.connection_manager.rollback_prepared_room_assignment(
                        player_id,
                        room.id,
                        membership_stamp.epoch,
                    );
                    self.release_join_creation_lock(&creation_lock).await;
                    if drain_canceled_creation {
                        self.reject_join_for_shutdown_drain(player_id, operation_id)
                            .await;
                    } else if let Some(operation_id) = operation_id {
                        let _ = self
                            .send_room_operation_failure_to_player(
                                player_id,
                                operation_id,
                                "Room join could not be finalized",
                                Some(crate::protocol::ErrorCode::StorageError),
                            )
                            .await;
                    }
                    return;
                }
                self.release_join_creation_lock(&creation_lock).await;
                terminal_response_committed.store(true, Ordering::Release);
                #[cfg(test)]
                self.trigger_owned_room_operation_panic_for_test(
                    super::OwnedRoomOperationPanicPoint::JoinAfterTerminal,
                );
                // The baseline reached the joiner and membership is live.
                // Refresh before peer publication can wait on full queues, so
                // the accepted joiner cannot expire as inactive (#2177).
                if refresh_activity_on_accept {
                    self.refresh_client_activity_while_open(player_id, source_close)
                        .await;
                }

                let Some(current_room) = baseline_room
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                else {
                    tracing::error!(%player_id, room_id = %room.id, "Delivered room baseline did not retain its source snapshot");
                    let mut player_snapshot =
                        room.players
                            .get(player_id)
                            .cloned()
                            .unwrap_or_else(|| PlayerInfo {
                                id: *player_id,
                                name: player_name.clone(),
                                is_authority: room.authority_player == Some(*player_id),
                                is_ready: false,
                                // Wall clock (durable record): membership
                                // stamp on a durable room-state row.
                                connected_at: Some(jiff::Timestamp::now()),
                                connection_info: None,
                                epoch: None,
                                seq: None,
                                sender_index: None,
                                region_id: room.region_id.clone(),
                                game_data_codecs: None,
                                game_data_format: None,
                            });
                    player_snapshot.epoch = Some(membership_stamp.epoch);
                    player_snapshot.seq = Some(membership_stamp.seq);
                    player_snapshot.sender_index = Some(membership_stamp.sender_index);
                    if self.protocol_config().enable_game_data_codecs {
                        self.connection_manager
                            .fill_player_codec_profile(&mut player_snapshot);
                    }
                    let opening = Arc::new(ServerMessage::PlayerJoined {
                        player: player_snapshot.clone(),
                    });
                    self.terminate_room_generation_after_publication_failure(
                        *player_id,
                        room.id,
                        membership_stamp.epoch,
                        player_snapshot,
                        room.authority_player == Some(*player_id),
                        "join_baseline_snapshot",
                    )
                    .await;
                    if let Err(error) = self
                        .publish_join_lifecycle_fallback(room.id, *player_id, opening)
                        .await
                    {
                        tracing::error!(%player_id, room_id = %room.id, %error, "Failed to publish opening lifecycle before terminating inconsistent join");
                    }
                    return;
                };
                // Application claims now happen in both admission modes
                // (issue #520), so the post-publication ack is mode-agnostic.
                if let (Some(application_id), Some(client_application_id)) =
                    (current_room.application_id, self.client_app_id(player_id))
                {
                    if application_id == client_application_id {
                        self.mark_pending_room_application_claim_adopted(
                            current_room.id,
                            application_id,
                        );
                    }
                }
                let is_authority = current_room.authority_player == Some(*player_id);

                // Notify other players. This is a v3 wire snapshot, so it
                // carries the joiner's current incarnation epoch (Some after the
                // `assign_client_to_room` above bumped it); pre-v3 (v2)
                // recipients have it stripped per-recipient in `websocket::sending`.
                let mut player_info =
                    current_room
                        .players
                        .get(player_id)
                        .cloned()
                        .unwrap_or_else(|| PlayerInfo {
                            id: *player_id,
                            name: player_name,
                            is_authority,
                            is_ready: false,
                            // Wall clock (durable record): membership stamp
                            // on a durable room-state row.
                            connected_at: Some(jiff::Timestamp::now()),
                            connection_info: None,
                            epoch: None,
                            seq: None,
                            sender_index: None,
                            region_id: self.region_id().to_string(),
                            game_data_codecs: None,
                            game_data_format: None,
                        });
                player_info.is_authority = is_authority;
                player_info.is_ready = false;
                player_info.epoch = Some(membership_stamp.epoch);
                player_info.seq = Some(membership_stamp.seq);
                // The writer sends the index to compact recipients only, and
                // the codec profile to codec recipients only (#2057).
                player_info.sender_index = Some(membership_stamp.sender_index);
                if self.protocol_config().enable_game_data_codecs {
                    self.connection_manager
                        .fill_player_codec_profile(&mut player_info);
                }
                let (committed, repair_uncommitted) = if current_room.lobby_state
                    == LobbyState::Finalized
                {
                    (
                        self.publish_finalized_join_membership(
                            Arc::clone(&current_room),
                            *player_id,
                            player_info,
                            room_event_guard,
                        )
                        .await,
                        true,
                    )
                } else {
                    let player_joined = Arc::new(ServerMessage::PlayerJoined {
                        player: player_info,
                    });
                    let replay_message = Arc::clone(&player_joined);
                    let committed = Arc::new(AtomicBool::new(false));
                    let committed_in_hook = Arc::clone(&committed);
                    let room_id_for_replay = room.id;
                    let joiner_id = *player_id;
                    let expected_epoch = membership_stamp.epoch;
                    let coordinator = Arc::clone(&self.message_coordinator);
                    let connection_manager = Arc::clone(&self.connection_manager);
                    let reconnection_manager = self.reconnection_manager.clone();
                    let drain = self.shutdown_drain_receiver();
                    let completion = self.message_coordinator.enqueue_room_event(
                        room_event_guard,
                        Box::new(move || {
                            Box::pin(async move {
                                let membership_is_current = || {
                                    connection_manager
                                        .current_relay_stamp_in_room(
                                            &joiner_id,
                                            &room_id_for_replay,
                                        )
                                        .is_some_and(|stamp| stamp.epoch == expected_epoch)
                                };
                                coordinator
                                    .broadcast_to_room_except_if_with_hook(
                                        &room_id_for_replay,
                                        &joiner_id,
                                        player_joined,
                                        &membership_is_current,
                                        drain,
                                        Box::new(move || {
                                            Box::pin(async move {
                                                if let Some(reconnection_manager) =
                                                    reconnection_manager
                                                {
                                                    reconnection_manager
                                                        .record_room_event(
                                                            &room_id_for_replay,
                                                            replay_message.as_ref(),
                                                        )
                                                        .await;
                                                }
                                                committed_in_hook.store(true, Ordering::Release);
                                            })
                                        }),
                                    )
                                    .await
                            })
                        }),
                    );
                    let publication_failed = match completion.await {
                        Ok(_) => false,
                        Err(error) => {
                            tracing::error!(%player_id, room_id = %room.id, %error, "Owned room-join publication job failed");
                            true
                        }
                    };
                    (committed.load(Ordering::Acquire), publication_failed)
                };
                if !committed {
                    // A predicate/drain cancellation is an intentional absence
                    // of peer traffic after the joiner already received its
                    // authoritative baseline. Only a failed FIFO job needs the
                    // terminal-generation repair below.
                    if repair_uncommitted {
                        let repair_guard = panic_recovery
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .room_event_guard
                            .clone();
                        if let Some(repair_guard) = repair_guard {
                            self.repair_panicked_join_publication_locked(
                                *player_id,
                                Arc::clone(&current_room),
                                membership_stamp.epoch,
                                repair_guard,
                            )
                            .await;
                        }
                        return;
                    }
                }
                panic_recovery
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .room_event_guard
                    .take();
                lifecycle_finalized.store(true, Ordering::Release);

                // Check if room should transition to lobby state
                if current_room.should_enter_lobby() {
                    if let Err(e) = self
                        .room_coordinator
                        .transition_room_to_lobby(&room.id)
                        .await
                    {
                        tracing::error!("Failed to transition room to lobby: {}", e);
                    }
                }

                tracing::info!(
                    %player_id,
                    room_id = %room.id,
                    %game_name,
                    room_code = %room.code,
                    instance_id = %self.instance_id,
                    "Player joined room with process-local coordination"
                );
            }
            Err(error) => {
                // Each cause carries its own client `ErrorCode` via an
                // exhaustive, compiler-checked `match` (see `JoinRoomError`): a
                // business rejection (room full / per-game cap) is never
                // conflated with an infrastructure fault.
                let Some(error_code) = error.error_code() else {
                    return;
                };
                let reason = error.to_string();
                let _ = self
                    .send_join_failure_to_player(player_id, reason, Some(error_code), operation_id)
                    .await;
            }
        }
    }

    /// Resolve the creation-time spectator capacity for a room with the given
    /// player ceiling (issue #525). `None` means unlimited.
    fn default_max_spectators(&self, max_players: u8) -> Option<u8> {
        match self.config.default_max_spectators {
            // Explicit operator opt-out: unlimited spectators.
            Some(0) => None,
            Some(fixed) => Some(fixed),
            // Auto (default): roster-bound capacity of 2× the player ceiling.
            None => Some(max_players.saturating_mul(2).max(1)),
        }
    }

    async fn create_room_with_generated_code(
        &self,
        player_id: &PlayerId,
        game_name: &str,
        player_name: &str,
        max_players: u8,
        supports_authority: bool,
        password: Option<&str>,
        source_close: Option<&ConnectionCloseSignal>,
    ) -> Result<
        (
            Room,
            crate::coordination::RoomEventMutationGuard,
            RoomAdmissionKind,
            Option<LeaseRenewalGuard>,
        ),
        JoinRoomError,
    > {
        for attempt in 1..=GENERATED_ROOM_CODE_MAX_ATTEMPTS {
            let candidate = self.generate_region_room_code();
            match self
                .join_room_with_coordination(
                    player_id,
                    game_name,
                    &candidate,
                    player_name,
                    max_players,
                    supports_authority,
                    RoomAdmissionIntent::CreateOnly,
                    password,
                    source_close,
                )
                .await
            {
                Ok(result) => {
                    if attempt > 1 {
                        self.metrics.increment_room_code_retry_successes();
                    }
                    return Ok(result);
                }
                Err(JoinRoomError::RoomCodeCollision) => {
                    self.metrics.increment_room_code_collisions();
                    if attempt == 1 {
                        self.metrics.increment_room_code_retry_operations();
                    }
                    if attempt < GENERATED_ROOM_CODE_MAX_ATTEMPTS {
                        tracing::warn!(
                            attempt,
                            max_attempts = GENERATED_ROOM_CODE_MAX_ATTEMPTS,
                            "Generated room code collided; retrying with a new candidate"
                        );
                    }
                }
                Err(error) => return Err(error),
            }
        }

        tracing::error!(
            attempts = GENERATED_ROOM_CODE_MAX_ATTEMPTS,
            "Generated room code retry budget exhausted"
        );
        self.metrics.increment_room_code_retry_exhaustions();
        Err(JoinRoomError::RoomCodeRetryExhausted {
            attempts: GENERATED_ROOM_CODE_MAX_ATTEMPTS,
        })
    }

    /// Leave room with coordination
    pub async fn leave_room(self: &Arc<Self>, player_id: &PlayerId) {
        self.leave_room_operation(player_id, None).await;
    }

    async fn publish_leave_lifecycle_fallback(
        &self,
        room_id: RoomId,
        departed_player: PlayerId,
        player_left: Option<Arc<ServerMessage>>,
        was_authority: bool,
        player_left_committed: &Arc<AtomicBool>,
        authority_committed: &Arc<AtomicBool>,
    ) -> anyhow::Result<()> {
        if let Some(player_left) = player_left {
            let replay_message = Arc::clone(&player_left);
            let reconnection_manager = self.reconnection_manager.clone();
            let player_left_committed = Arc::clone(player_left_committed);
            let (_drain_owner, drain) = tokio::sync::watch::channel(false);
            self.message_coordinator
                .broadcast_to_room_except_if_with_hook(
                    &room_id,
                    &departed_player,
                    player_left,
                    &|| true,
                    drain,
                    Box::new(move || {
                        Box::pin(async move {
                            if let Some(reconnection_manager) = reconnection_manager {
                                reconnection_manager
                                    .record_room_event(&room_id, replay_message.as_ref())
                                    .await;
                            }
                            player_left_committed.store(true, Ordering::Release);
                        })
                    }),
                )
                .await?;
        }

        if was_authority {
            let authority_cleared = Arc::new(ServerMessage::AuthorityChanged {
                authority_player: None,
                you_are_authority: false,
            });
            let replay_authority = Arc::clone(&authority_cleared);
            let reconnection_manager = self.reconnection_manager.clone();
            let authority_committed = Arc::clone(authority_committed);
            let (_drain_owner, drain) = tokio::sync::watch::channel(false);
            self.message_coordinator
                .broadcast_to_room_except_if_with_hook(
                    &room_id,
                    &departed_player,
                    authority_cleared,
                    &|| true,
                    drain,
                    Box::new(move || {
                        Box::pin(async move {
                            if let Some(reconnection_manager) = reconnection_manager {
                                reconnection_manager
                                    .record_room_event(&room_id, replay_authority.as_ref())
                                    .await;
                            }
                            authority_committed.store(true, Ordering::Release);
                        })
                    }),
                )
                .await?;
        }
        Ok(())
    }

    pub(super) async fn leave_room_operation(
        self: &Arc<Self>,
        player_id: &PlayerId,
        operation_id: Option<crate::protocol::RoomOperationId>,
    ) {
        self.leave_room_operation_from_lifecycle(player_id, operation_id, None)
            .await;
    }

    pub(super) async fn leave_room_operation_from_lifecycle(
        self: &Arc<Self>,
        player_id: &PlayerId,
        operation_id: Option<crate::protocol::RoomOperationId>,
        source_lifecycle: Option<Arc<super::ClientLifecycle>>,
    ) {
        let server = Arc::clone(self);
        let player_id = *player_id;
        let terminal_response_committed = Arc::new(AtomicBool::new(false));
        let terminal_response_committed_in_task = Arc::clone(&terminal_response_committed);
        let task = tokio::spawn(async move {
            let outcome = AssertUnwindSafe(Arc::clone(&server).leave_room_owned(
                player_id,
                true,
                operation_id,
                terminal_response_committed_in_task,
                source_lifecycle,
            ))
            .catch_unwind()
            .await;
            if outcome.is_err() {
                tracing::error!(%player_id, "Owned room leave transaction panicked");
                if !terminal_response_committed.load(Ordering::Acquire) {
                    server
                        .send_unexpected_room_operation_failure(
                            player_id,
                            operation_id,
                            "Room leave failed unexpectedly",
                        )
                        .await;
                }
            }
        });
        if let Err(error) = task.await {
            tracing::error!(%player_id, %error, "Owned room leave transaction failed");
        }
    }

    /// Send one failed leave reply: a correlated room-operation result or a
    /// legacy top-level error. A closing source socket gets no reply.
    async fn send_leave_failure(
        &self,
        player_id: &PlayerId,
        operation_id: Option<crate::protocol::RoomOperationId>,
        source_close: Option<&ConnectionCloseSignal>,
        message: &str,
        error_code: ErrorCode,
    ) {
        if source_close.is_some_and(|close| close.requested_reason().is_some()) {
            return;
        }
        if let Some(operation_id) = operation_id {
            let _ = self
                .send_room_operation_failure_to_player(
                    player_id,
                    operation_id,
                    message,
                    Some(error_code),
                )
                .await;
        } else if let Some(close) = source_close {
            self.send_error_to_player_on_socket(player_id, close, message.to_string(), error_code)
                .await;
        } else {
            let _ = self
                .send_error_to_player(player_id, message.to_string(), Some(error_code))
                .await;
        }
    }

    async fn leave_room_owned(
        self: Arc<Self>,
        player_id: PlayerId,
        notify_player: bool,
        operation_id: Option<crate::protocol::RoomOperationId>,
        terminal_response_committed: Arc<AtomicBool>,
        source_lifecycle: Option<Arc<super::ClientLifecycle>>,
    ) {
        #[cfg(test)]
        self.trigger_owned_room_operation_panic_for_test(
            super::OwnedRoomOperationPanicPoint::LeaveBeforeTerminal,
        );
        let player_id = &player_id;
        let socket_dispatched = source_lifecycle.is_some();
        let Some(lifecycle) =
            source_lifecycle.or_else(|| self.connection_manager.client_lifecycle(player_id))
        else {
            #[cfg(test)]
            self.pause_after_missing_lifecycle_leave_for_test().await;
            // A leave from a removed socket has no assignment to clear. A
            // reconnect can install a new lifecycle under this player ID
            // before the old request resumes; it must not leave that seat.
            return;
        };
        let lock_lifecycle = Arc::clone(&lifecycle).lock_owned();
        let (source_close, _lifecycle_guard) = if socket_dispatched {
            let Some(close) = self
                .connection_manager
                .close_signal_for_lifecycle(player_id, &lifecycle)
            else {
                return;
            };
            let Some(guard) = close.while_open(lock_lifecycle).await else {
                return;
            };
            (Some(close), guard)
        } else {
            (None, lock_lifecycle.await)
        };
        let effective_player_id = lifecycle.player_id();
        if effective_player_id != *player_id
            || !self
                .connection_manager
                .lifecycle_matches(&effective_player_id, &lifecycle)
        {
            return;
        }
        self.leave_room_locked_operation(
            &effective_player_id,
            notify_player,
            operation_id,
            terminal_response_committed,
            None,
            LeaveRoomAdmission::Acquire(source_close.as_ref()),
            socket_dispatched,
        )
        .await;
    }

    /// Room departure after the caller acquired the connection lifecycle gate.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(super) async fn leave_room_locked(
        self: &Arc<Self>,
        player_id: &PlayerId,
        notify_player: bool,
    ) {
        self.leave_room_locked_operation(
            player_id,
            notify_player,
            None,
            Arc::new(AtomicBool::new(false)),
            None,
            LeaveRoomAdmission::Acquire(None),
            false,
        )
        .await;
    }

    /// Finish a moderation departure using its admitted room and lifecycle gates.
    pub(super) async fn leave_room_with_gate(
        self: &Arc<Self>,
        player_id: &PlayerId,
        room_id: RoomId,
        room_event_guard: RoomEventMutationGuard,
    ) {
        self.leave_room_locked_operation(
            player_id,
            false,
            None,
            Arc::new(AtomicBool::new(false)),
            None,
            LeaveRoomAdmission::Held(room_id, room_event_guard),
            false,
        )
        .await;
    }

    /// Continue a retained departure while the caller holds the socket lifecycle gate.
    pub(super) async fn leave_room_for_unregister(
        self: &Arc<Self>,
        player_id: &PlayerId,
        departure: Arc<UnregisterDeparture>,
    ) {
        self.leave_room_locked_operation(
            player_id,
            false,
            None,
            Arc::new(AtomicBool::new(false)),
            Some(departure),
            LeaveRoomAdmission::Acquire(None),
            false,
        )
        .await;
    }

    #[tracing::instrument(
        name = "room.leave",
        skip_all,
        fields(
            player_id = %player_id,
            room_id = tracing::field::Empty,
            room_code = tracing::field::Empty,
            instance_id = %self.instance_id
        )
    )]
    async fn leave_room_locked_operation(
        self: &Arc<Self>,
        player_id: &PlayerId,
        notify_player: bool,
        operation_id: Option<crate::protocol::RoomOperationId>,
        terminal_response_committed: Arc<AtomicBool>,
        departure: Option<Arc<UnregisterDeparture>>,
        admission: LeaveRoomAdmission<'_>,
        refresh_activity_on_accept: bool,
    ) {
        let refresh_source_close = match &admission {
            LeaveRoomAdmission::Acquire(close) => *close,
            LeaveRoomAdmission::Held(_, _) => None,
        };
        let departure = departure.or_else(|| {
            self.connection_manager
                .client_lifecycle(player_id)
                .and_then(|lifecycle| lifecycle.unregister_departure(None))
        });
        let leave_span = tracing::Span::current();
        let (room_id, room_event_guard) = match admission {
            LeaveRoomAdmission::Held(room_id, guard) => (room_id, guard),
            LeaveRoomAdmission::Acquire(source_close) => {
                let Some(room_id) = departure
                    .as_ref()
                    .map(|progress| progress.room_id)
                    .or(self.get_client_room(player_id).await)
                else {
                    if notify_player {
                        self.send_leave_failure(
                            player_id,
                            operation_id,
                            source_close,
                            "Not currently in a room",
                            crate::protocol::ErrorCode::NotInRoom,
                        )
                        .await;
                    }
                    return;
                };
                let lock_room = self.message_coordinator.lock_room_event_mutation(&room_id);
                let guard = if let Some(close) = source_close {
                    let Some(guard) = close.while_open(lock_room).await else {
                        return;
                    };
                    // Close and voluntary leave compete for the seat until room admission.
                    let Some(guard) = close.commit_if_open(|| guard) else {
                        return;
                    };
                    guard
                } else {
                    lock_room.await
                };
                (room_id, guard)
            }
        };
        leave_span.record("room_id", tracing::field::display(room_id));

        let retained_authority = departure.as_ref().is_some_and(|progress| {
            progress.was_authority.load(Ordering::Acquire)
                && !progress.authority_committed.load(Ordering::Acquire)
        });

        // Whether this departure vacated the room's authority role. Storage
        // clears `authority_player` on removal without telling anyone, so the
        // remaining members are notified from here (see the room-event job
        // below) — the documented "authority player leaves/disconnects" contract
        // in `docs/concepts/authority.md`.
        let was_authority;

        // Remove player from room in database
        match self
            .database
            .remove_player_from_room(&room_id, player_id)
            .await
        {
            Ok(Some(removed_player)) => {
                // The stored flag is kept equal to `authority_player` by
                // storage (see `GameDatabase::add_player_to_room`), so the
                // removed record is the authoritative answer.
                was_authority = removed_player.is_authority;
                self.pending_durable_player_detaches
                    .remove(&(room_id, *player_id));
            }
            Ok(None) => {
                // Nothing was removed here, so no authority was vacated here
                // either: whichever path removed the row already cleared the
                // role (removal and authority clearing are one storage action).
                was_authority = false;
                // Persistence is authoritative. A stale local assignment can
                // survive a prior removal path, so converge routing and publish
                // the terminal event below even though this call did not
                // perform the durable removal itself.
                tracing::warn!(%player_id, %room_id, "Player persistence entry was already absent during leave");
                self.pending_durable_player_detaches
                    .remove(&(room_id, *player_id));
            }
            Err(e) => {
                if notify_player {
                    // A live caller can retry safely, so preserve its complete
                    // role when the durable outcome is unknown.
                    tracing::error!(%player_id, %room_id, error = %e, "Failed to remove player from room");
                    drop(room_event_guard);
                    self.send_leave_failure(
                        player_id,
                        operation_id,
                        refresh_source_close,
                        "Failed to leave room",
                        crate::protocol::ErrorCode::StorageError,
                    )
                    .await;
                    return;
                }

                // A physically dead socket cannot retain a local assignment:
                // that would prevent connection removal and make its pending
                // reconnect claim unclaimable. Publish the terminal route
                // transition below while leaving the durable member in place.
                // The generic durable-detach backlog retries removal whether or
                // not reconnect support is enabled; reconnect claims clear that
                // backlog before publishing a restored generation.
                tracing::warn!(%player_id, %room_id, error = %e, "Storage removal failed during disconnect; forcing local terminal teardown");
                self.pending_durable_player_detaches
                    .insert((room_id, *player_id), None);
                was_authority = match self
                    .database
                    .request_room_authority(&room_id, player_id, false)
                    .await
                {
                    // A granted release means this member held the role, so the
                    // remaining members still need the cleared-authority event.
                    Ok(outcome) => outcome.granted(),
                    Err(authority_error) => {
                        // Durable cleanup publishes the release if its removed
                        // record still owns the role after this failed attempt.
                        tracing::warn!(%player_id, %room_id, error = %authority_error, "Failed to clear disconnected authority after storage removal error");
                        false
                    }
                };
            }
        }

        let was_authority = if let Some(progress) = &departure {
            progress
                .was_authority
                .fetch_or(was_authority, Ordering::AcqRel);
            progress.was_authority.load(Ordering::Acquire)
        } else {
            was_authority
        };

        if retained_authority {
            match self
                .database
                .get_room_player_snapshot(&room_id, player_id)
                .await
            {
                Ok(Some(snapshot)) if snapshot.authority_player.is_none() => {}
                Ok(_) => {
                    // A later grant supersedes this delayed clear under the room gate.
                    if let Some(progress) = &departure {
                        progress.authority_committed.store(true, Ordering::Release);
                    }
                }
                Err(error) => {
                    tracing::warn!(%player_id, %room_id, %error, "Failed to revalidate retained authority departure");
                    return;
                }
            }
        }

        // The player is out of the room: its pre-issued reconnection token
        // must not stay claimable. On the DISCONNECT path this is a no-op
        // (register_disconnection_for_reconnect already consumed the entry
        // before unregistration reaches this method); on a voluntary
        // LeaveRoom it is the discard that keeps the token map bounded by
        // currently-joined players.
        self.discard_pre_issued_reconnection_token(player_id).await;

        // Capture the terminal stamp and remove room routing atomically with
        // respect to relay allocation and recipient snapshots.
        let connection_manager = Arc::clone(&self.connection_manager);
        let departed_player = *player_id;
        let leaving_room = room_id;
        let previous_tail = departure
            .as_ref()
            .and_then(|progress| progress.terminal_tail());
        let progress_for_unroute = departure.clone();
        let metrics_for_unroute = Arc::clone(&self.metrics);
        let unroute = self.message_coordinator.unroute_local_client_with_tail(
            departed_player,
            room_id,
            Box::new(move || {
                connection_manager
                    .clear_room_assignment_with_tail(&departed_player, &leaving_room)
                    .map(|(delivery, stamp)| {
                        if let Some(progress) = &progress_for_unroute {
                            if progress.retain_terminal_tail((stamp.epoch, stamp.seq)) {
                                metrics_for_unroute.increment_players_left();
                            }
                        }
                        (delivery, stamp.epoch, stamp.seq)
                    })
            }),
        );
        let unroute = if departure.is_some() {
            AssertUnwindSafe(unroute)
                .catch_unwind()
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Terminal unroute panicked")))
        } else {
            unroute.await
        };
        /*
            A callback tail survives a coordinator panic. The retry reconciles
            that room's route before reusing the captured watermark.
        */
        let terminal_tail = match (unroute, previous_tail) {
            (Ok(Some(tail)), _) => tail,
            (Ok(None), Some(tail)) => tail,
            (Ok(None), None) => {
                // Deliberate fail-closed answer to a guarded-semantics
                // divergence (#469): no relay watermark was captured, and the
                // honest alternatives are all worse. A watermark-less
                // `PlayerLeft` is rejected by both maintained clients'
                // accountability layers (a v3 `PlayerLeft` without
                // `epoch`/`final_seq` fails closed), a borrowed or zeroed
                // watermark would corrupt the room's delivery accounting, and
                // suppressing only the publication keeps local routing swept
                // while the `error!` log and the coded refusal surface the
                // state. Peers reconcile the ghosted membership from their
                // next baseline.
                tracing::error!(%player_id, %room_id, "Terminal unroute found no relay watermark; suppressing incomplete PlayerLeft");
                drop(room_event_guard);
                if let Some(operation_id) = operation_id {
                    let _ = self
                        .send_room_operation_failure_to_player(
                            player_id,
                            operation_id,
                            "Room departure could not be finalized",
                            Some(crate::protocol::ErrorCode::StorageError),
                        )
                        .await;
                }
                return;
            }
            (Err(error), _) => {
                tracing::error!(%player_id, %room_id, %error, "Failed to atomically unroute departing player");
                drop(room_event_guard);
                if let Some(operation_id) = operation_id {
                    let _ = self
                        .send_room_operation_failure_to_player(
                            player_id,
                            operation_id,
                            "Room departure could not be finalized",
                            Some(crate::protocol::ErrorCode::StorageError),
                        )
                        .await;
                }
                return;
            }
        };
        // `players_left` measures the logical membership transition observed
        // by clients, not whether this invocation deleted a storage row. Count
        // exactly once at the successful terminal unroute; later durable
        // repair is storage bookkeeping only.
        if departure.is_none() {
            self.metrics.increment_players_left();
        }

        if self.is_draining() {
            tracing::info!(
                %player_id,
                %room_id,
                "Skipping normal room-leave traffic because shutdown drain started"
            );
            if let Some(operation_id) = operation_id {
                if matches!(
                    self.message_coordinator
                        .try_send_to_player(
                            player_id,
                            Arc::new(
                                ServerMessage::RoomLeft
                                    .correlate_room_operation(Some(operation_id)),
                            ),
                        )
                        .await,
                    Ok(true)
                ) {
                    terminal_response_committed.store(true, Ordering::Release);
                }
            }
            #[cfg(test)]
            if terminal_response_committed.load(Ordering::Acquire) {
                self.trigger_owned_room_operation_panic_for_test(
                    super::OwnedRoomOperationPanicPoint::LeaveAfterTerminal,
                );
            }
            return;
        }

        // Queue the directed acknowledgement and room lifecycle delta as one
        // owned FIFO job before releasing the mutation gate. Once persistence
        // and routing say the member left, canceling this request cannot strand
        // peers without PlayerLeft. An unexpected disconnect deliberately skips
        // RoomLeft; the terminal close is that socket's observable transition.
        let player_left = ServerMessage::PlayerLeft {
            player_id: *player_id,
            epoch: Some(terminal_tail.0),
            final_seq: Some(terminal_tail.1),
        };
        let player_left = Arc::new(player_left);
        let player_left_for_recovery = Arc::clone(&player_left);
        let player_left_for_job_recovery = Arc::clone(&player_left);
        let replay_message = Arc::clone(&player_left);
        let room_id_for_replay = room_id;
        let drain = self.shutdown_drain_receiver();
        let acknowledgement_predicate_drain = drain.clone();
        let acknowledgement_delivery_drain = drain.clone();
        let broadcast_predicate_drain = drain.clone();
        let authority_predicate_drain = drain.clone();
        let authority_delivery_drain = drain.clone();
        let coordinator = Arc::clone(&self.message_coordinator);
        let authority_coordinator = Arc::clone(&self.message_coordinator);
        let reconnection_manager = self.reconnection_manager.clone();
        let authority_reconnection_manager = self.reconnection_manager.clone();
        let committed = departure.as_ref().map_or_else(
            || Arc::new(AtomicBool::new(false)),
            |progress| Arc::clone(&progress.player_left_committed),
        );
        let committed_in_hook = Arc::clone(&committed);
        let committed_for_authority = Arc::clone(&committed);
        let committed_for_job_recovery = Arc::clone(&committed);
        let authority_committed = departure.as_ref().map_or_else(
            || Arc::new(AtomicBool::new(false)),
            |progress| Arc::clone(&progress.authority_committed),
        );
        let authority_committed_in_hook = Arc::clone(&authority_committed);
        let authority_committed_for_job_recovery = Arc::clone(&authority_committed);
        let authority_failed = Arc::new(AtomicBool::new(false));
        let authority_failed_in_job = Arc::clone(&authority_failed);
        let terminal_response_committed_in_job = Arc::clone(&terminal_response_committed);
        let terminal_response_committed_for_job_recovery = Arc::clone(&terminal_response_committed);
        let server_for_job_recovery = Arc::clone(self);
        #[cfg(test)]
        let owned_room_operation_panic = Arc::clone(&self.owned_room_operation_panic);
        // Retain the exact lease outside the FIFO job as well. If the lane
        // itself fails after dropping its copy, outer recovery must still run
        // before a later room mutation can overtake missing leave stages.
        let room_event_guard_for_recovery = room_event_guard.clone();
        let completion = self.message_coordinator.enqueue_room_event(
            room_event_guard,
            Box::new(move || {
                Box::pin(async move {
                    let outcome = AssertUnwindSafe(async {
                    #[cfg(test)]
                    if owned_room_operation_panic
                        .compare_exchange(
                            super::OwnedRoomOperationPanicPoint::LeaveJobBeforeTerminal as u8,
                            0,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        panic!("injected owned room-operation event panic");
                    }
                    if notify_player {
                        let should_acknowledge = || !*acknowledgement_predicate_drain.borrow();
                        if matches!(
                            coordinator
                                .send_to_player_if(
                                    &departed_player,
                                    Arc::new(
                                        ServerMessage::RoomLeft
                                            .correlate_room_operation(operation_id),
                                    ),
                                    &should_acknowledge,
                                    acknowledgement_delivery_drain,
                                )
                                .await,
                            Ok(true)
                        ) {
                            terminal_response_committed_in_job.store(true, Ordering::Release);
                        }
                    }
                    #[cfg(test)]
                    if owned_room_operation_panic
                        .compare_exchange(
                            super::OwnedRoomOperationPanicPoint::LeaveJobAfterTerminal as u8,
                            0,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        panic!("injected owned room-operation event panic");
                    }

                    let should_broadcast = || !*broadcast_predicate_drain.borrow();
                    let departure = if committed_for_authority.load(Ordering::Acquire) {
                        Ok(false)
                    } else { coordinator
                        .broadcast_to_room_except_if_with_hook(
                            &room_id_for_replay,
                            &departed_player,
                            player_left,
                            &should_broadcast,
                            drain,
                            Box::new(move || {
                                Box::pin(async move {
                                    if let Some(reconnection_manager) = reconnection_manager {
                                        reconnection_manager
                                            .record_room_event(
                                                &room_id_for_replay,
                                                replay_message.as_ref(),
                                            )
                                            .await;
                                    }
                                    committed_in_hook.store(true, Ordering::Release);
                                })
                            }),
                        )
                        .await };

                    // Only announce a cleared role behind a `PlayerLeft` that
                    // committed: the event is defined as the explanation of that
                    // departure, and a cleared authority with no departure in
                    // front of it leaves a client unable to attribute it. The
                    // commit hook is the predicate — the broadcast's `Ok(true)`
                    // means a live recipient was enqueued, which is false for a
                    // room whose remaining members are all awaiting reconnect,
                    // exactly when the replay record matters most.
                    if was_authority && committed_for_authority.load(Ordering::Acquire)
                        && !authority_committed_for_job_recovery.load(Ordering::Acquire) {
                        // Storage already cleared `authority_player`; announce it
                        // inside this same FIFO job so it can never precede the
                        // `PlayerLeft` that explains it. `authority_player: None`
                        // makes the per-recipient projection uniform, so every
                        // remaining member sees `you_are_authority: false` and can
                        // claim the vacant role with `AuthorityRequest`.
                        let authority_cleared = Arc::new(ServerMessage::AuthorityChanged {
                            authority_player: None,
                            you_are_authority: false,
                        });
                        let replay_authority = Arc::clone(&authority_cleared);
                        let should_announce = || !*authority_predicate_drain.borrow();
                        if let Err(error) = authority_coordinator
                            .broadcast_to_room_except_if_with_hook(
                                &room_id_for_replay,
                                &departed_player,
                                authority_cleared,
                                &should_announce,
                                authority_delivery_drain,
                                Box::new(move || {
                                    Box::pin(async move {
                                        if let Some(reconnection_manager) =
                                            authority_reconnection_manager
                                        {
                                            reconnection_manager
                                                .record_room_event(
                                                    &room_id_for_replay,
                                                    replay_authority.as_ref(),
                                                )
                                                .await;
                                        }
                                        authority_committed_in_hook.store(true, Ordering::Release);
                                    })
                                }),
                            )
                            .await
                        {
                            authority_failed_in_job.store(true, Ordering::Release);
                            tracing::error!(
                                player_id = %departed_player,
                                room_id = %room_id_for_replay,
                                %error,
                                "Failed to announce authority cleared by departure"
                            );
                        }
                    }

                        departure
                    })
                    .catch_unwind()
                    .await;
                    match outcome {
                        Ok(Ok(departure)) if !authority_failed.load(Ordering::Acquire) => {
                            return Ok(departure);
                        }
                        Ok(Ok(_)) => {
                            tracing::error!(player_id = %departed_player, room_id = %room_id_for_replay, "Room-leave publication omitted the authority lifecycle stage");
                        }
                        Ok(Err(error)) => {
                            tracing::error!(player_id = %departed_player, room_id = %room_id_for_replay, %error, "Owned room-leave publication job failed");
                        }
                        Err(_) => {
                            tracing::error!(player_id = %departed_player, room_id = %room_id_for_replay, "Owned room-leave publication job panicked");
                        }
                    }
                    if !terminal_response_committed_for_job_recovery.load(Ordering::Acquire)
                        && server_for_job_recovery
                            .send_unexpected_room_operation_failure(
                                departed_player,
                                operation_id,
                                "Room leave failed unexpectedly",
                            )
                            .await
                    {
                        terminal_response_committed_for_job_recovery
                            .store(true, Ordering::Release);
                    }
                    let mut player_left = (!committed_for_job_recovery.load(Ordering::Acquire))
                        .then(|| Arc::clone(&player_left_for_job_recovery));
                    let mut authority_missing = was_authority
                        && !authority_committed_for_job_recovery.load(Ordering::Acquire);
                    if let Err(error) = server_for_job_recovery
                        .publish_leave_lifecycle_fallback(
                            room_id_for_replay,
                            departed_player,
                            player_left.take(),
                            authority_missing,
                            &committed_for_job_recovery,
                            &authority_committed_for_job_recovery,
                        )
                        .await
                    {
                        tracing::error!(player_id = %departed_player, room_id = %room_id_for_replay, %error, "Room-leave in-lane recovery failed; retrying missing stages");
                        player_left = (!committed_for_job_recovery.load(Ordering::Acquire))
                            .then(|| Arc::clone(&player_left_for_job_recovery));
                        authority_missing = was_authority
                            && !authority_committed_for_job_recovery.load(Ordering::Acquire);
                        if let Err(retry_error) = server_for_job_recovery
                            .publish_leave_lifecycle_fallback(
                                room_id_for_replay,
                                departed_player,
                                player_left,
                                authority_missing,
                                &committed_for_job_recovery,
                                &authority_committed_for_job_recovery,
                            )
                            .await
                        {
                            tracing::error!(player_id = %departed_player, room_id = %room_id_for_replay, %retry_error, "Room-leave in-lane recovery exhausted its retry");
                        }
                    }
                    Ok(true)
                })
            }),
        );
        if let Err(error) = completion.await {
            tracing::error!(%player_id, %room_id, %error, "Owned room-leave publication job failed");
            if !terminal_response_committed.load(Ordering::Acquire) {
                self.send_unexpected_room_operation_failure(
                    *player_id,
                    operation_id,
                    "Room leave failed unexpectedly",
                )
                .await;
            }
            let player_left =
                (!committed.load(Ordering::Acquire)).then_some(player_left_for_recovery);
            if let Err(repair_error) = self
                .publish_leave_lifecycle_fallback(
                    room_id,
                    *player_id,
                    player_left,
                    was_authority && !authority_committed.load(Ordering::Acquire),
                    &committed,
                    &authority_committed,
                )
                .await
            {
                tracing::error!(%player_id, %room_id, %repair_error, "Failed to repair room-leave lifecycle after publication panic");
            }
        }
        if committed.load(Ordering::Acquire) {
            self.queue_session_member_departure(&room_id, player_id);
        }
        drop(room_event_guard_for_recovery);
        // A routed voluntary leave that reached its terminal unroute is an
        // accepted frame. Refresh activity after releasing the room gate while
        // the caller still holds the lifecycle gate; refused leaves returned
        // earlier (#2177).
        if refresh_activity_on_accept {
            self.refresh_client_activity_while_open(player_id, refresh_source_close)
                .await;
        }
        #[cfg(test)]
        if terminal_response_committed.load(Ordering::Acquire) {
            self.trigger_owned_room_operation_panic_for_test(
                super::OwnedRoomOperationPanicPoint::LeaveAfterTerminal,
            );
        }
        if !committed.load(Ordering::Acquire) {
            tracing::debug!(%player_id, %room_id, "Skipping departure follow-up because PlayerLeft did not commit");
            return;
        }

        if self.is_draining() {
            tracing::info!(
                %player_id,
                %room_id,
                "Skipping departure session re-plan because shutdown drain started"
            );
            return;
        }

        // v3 mid-session re-planning (after the PlayerLeft broadcast): if the
        // departed player hosted the room's active non-relay session, re-elect
        // the host and re-emit fresh per-recipient SessionPlans. `leave_room`
        // is the single choke point for explicit LeaveRoom AND disconnects
        // (`unregister_client` routes through here), so one hook covers both.
        // Rooms without a stored plan (relay floor / pre-v3) return immediately
        // — pure v2 semantics, where PlayerLeft alone suffices.
        self.handle_session_member_departure(&room_id, player_id)
            .await;

        // A departure no longer regresses the lobby. `max_players` is a ceiling,
        // not a required count, so a partially-full room stays a valid lobby:
        // the remaining players keep their readiness and can still start the game
        // (an explicit `StartGame`, once all current players are ready). A
        // `Finalized` room likewise stays finalized (the running session is
        // re-planned by `handle_session_member_departure` above, not regressed).
        // The coordinator's in-memory ready set is NOT cleared here. Reads
        // filter it by current membership, and the entry itself is reclaimed
        // when the room is deleted — promptly by the empty-room cleanup loop,
        // and as an all-paths backstop by `prune_ready_players` (see
        // `src/server/maintenance.rs`). Keeping this hot path free of
        // coordinator coupling mirrors how session plans are handled (re-planned
        // here, swept for removal elsewhere).
        //
        // That membership filter is NOT sufficient on its own: the same id can
        // become a current member again, which re-satisfies it and resurrects
        // readiness this membership never declared. The join path drops it
        // instead (`forget_player_ready`, in `join_room_with_coordination`), so
        // a new membership starts unready while a reconnect — the same
        // membership resumed — keeps what it had.
        let latest_room_code = self.database.get_room_code(&room_id).await.ok().flatten();
        if let Some(code) = &latest_room_code {
            leave_span.record("room_code", tracing::field::display(code));
        }

        tracing::info!(
            %player_id,
            %room_id,
            room_code = latest_room_code.as_deref().unwrap_or("unknown"),
            instance_id = %self.instance_id,
            "Player left room with process-local coordination"
        );
    }

    /// Remove shutdown-drained membership without emitting normal leave traffic.
    ///
    /// During process shutdown every connected client is already getting the
    /// v3 `GoingAway` advisory and semantic 4000 close frame. Enqueuing normal
    /// `RoomLeft` / `PlayerLeft` traffic in between makes the shutdown contract
    /// noisy and can delay the close frame behind irrelevant room updates.
    pub(super) async fn remove_player_for_shutdown_drain(
        &self,
        player_id: &PlayerId,
        room_id: &RoomId,
    ) {
        let player_removed = match self
            .database
            .remove_player_from_room(room_id, player_id)
            .await
        {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(err) => {
                tracing::error!(%player_id, %room_id, error = %err, "Failed to remove draining player from room");
                false
            }
        };

        if player_removed {
            self.metrics.increment_players_left();
        }

        if self
            .connection_manager
            .clear_room_assignment(player_id)
            .is_none()
        {
            tracing::warn!(%player_id, %room_id, "Could not clear draining player's room assignment");
        }

        tracing::info!(
            %player_id,
            %room_id,
            instance_id = %self.instance_id,
            "Player removed from room during shutdown drain"
        );
    }

    /// Join a room with process-local admission coordination.
    #[allow(clippy::too_many_arguments)]
    async fn join_room_with_coordination(
        &self,
        player_id: &PlayerId,
        game_name: &str,
        room_code: &str,
        player_name: &str,
        max_players: u8,
        supports_authority: bool,
        admission_intent: RoomAdmissionIntent,
        password: Option<&str>,
        source_close: Option<&ConnectionCloseSignal>,
    ) -> Result<
        (
            Room,
            crate::coordination::RoomEventMutationGuard,
            RoomAdmissionKind,
            Option<LeaseRenewalGuard>,
        ),
        JoinRoomError,
    > {
        // Open-policy connections carry the AppContext resolved from their
        // optional Authenticate handshake (issue #520). Ownership scoping
        // applies in both modes; only the hard context requirement is
        // allowlist-specific. A context-less open-policy connection — one
        // that never authenticated — keeps the legacy unowned-room behavior.
        let client_app_context = if self.config.app_id_allowlist_enabled {
            match self.client_app_context(player_id) {
                Some(app_context) => Some(app_context),
                None => {
                    return Err(anyhow::anyhow!(
                        "allowlisted room admission is missing application context"
                    )
                    .into())
                }
            }
        } else {
            self.client_app_context(player_id)
        };
        let client_app_id = client_app_context.as_ref().map(|app| app.id);

        // Global lock order is room-code -> application-cap -> game-cap ->
        // server-cap. Every release happens in reverse order. Existing-room
        // joins acquire the application-cap lock only when claiming a legacy
        // unowned room.
        let lock_key = format!("room_join:{game_name}:{room_code}");
        let ttl = self.coordination_lock_ttl(ROOM_JOIN_LOCK_TTL);
        let acquire = self.distributed_lock.acquire(&lock_key, ttl);
        let handle = if let Some(close) = source_close {
            close
                .while_open(acquire)
                .await
                .ok_or(JoinRoomError::ConnectionClosed)?
        } else {
            acquire.await
        }?;
        let mut lock_renewal = self.keep_lock_renewed(handle, ttl);
        let lookup = self.database.get_room_id(game_name, room_code);
        let room_id = if let Some(close) = source_close {
            let Some(result) = close.while_open(lookup).await else {
                self.release_renewed_lock(&mut lock_renewal).await;
                return Err(JoinRoomError::ConnectionClosed);
            };
            result
        } else {
            lookup.await
        };
        let mut application_cap_lock: Option<LeaseRenewalGuard> = None;
        let mut game_cap_lock: Option<LeaseRenewalGuard> = None;
        let mut server_cap_lock: Option<LeaseRenewalGuard> = None;
        let mut room_event_guard = None;

        // Try to join existing room or create new one
        let result = match room_id {
            Ok(Some(_)) if matches!(admission_intent, RoomAdmissionIntent::CreateOnly) => {
                Err(JoinRoomError::RoomCodeCollision)
            }
            Ok(None) if matches!(admission_intent, RoomAdmissionIntent::JoinOnly) => {
                // Directory-style join (issue #625): a code that does not
                // resolve is refused, never created. Like the app-scoping
                // check below, the refusal does not distinguish an absent
                // room from an invisible one.
                Err(JoinRoomError::RoomNotFound)
            }
            Ok(Some(room_id)) => {
                // Admission, routing publication, the directed RoomJoined
                // baseline, and PlayerJoined enqueue share one room mutation
                // transaction. Returning this owned guard to the handler keeps
                // a second join/leave/ready transition from observing the DB
                // member before its route and lifecycle event are published.
                let lock_room = self.message_coordinator.lock_room_event_mutation(&room_id);
                let guard = if let Some(close) = source_close {
                    let guard = close.while_open(lock_room).await;
                    // Order admission against close at the handoff too. A
                    // ready lock future can return after close was requested.
                    let Some(guard) = guard.and_then(|guard| close.commit_if_open(|| guard)) else {
                        self.release_renewed_lock(&mut lock_renewal).await;
                        return Err(JoinRoomError::ConnectionClosed);
                    };
                    guard
                } else {
                    lock_room.await
                };
                room_event_guard = Some(guard);
                // The code lookup identifies only the mutation lane. Refresh
                // persistence after entering it so ownership, capacity, and
                // name checks never authorize from a stale pre-lock snapshot.
                let mut room = match self.database.get_room_by_id(&room_id).await {
                    Ok(Some(room)) => room,
                    Ok(None) => {
                        self.release_renewed_lock(&mut lock_renewal).await;
                        return Err(JoinRoomError::RoomNotFound);
                    }
                    Err(error) => {
                        self.release_renewed_lock(&mut lock_renewal).await;
                        return Err(error.into());
                    }
                };

                if self.pending_creation_rollbacks.contains_key(&room.id) {
                    self.release_renewed_lock(&mut lock_renewal).await;
                    return Err(JoinRoomError::RoomNotFound);
                }
                match self.database.is_room_published(&room.id).await {
                    Ok(true) => {}
                    Ok(false) => {
                        self.release_renewed_lock(&mut lock_renewal).await;
                        return Err(JoinRoomError::RoomNotFound);
                    }
                    Err(error) => {
                        self.release_renewed_lock(&mut lock_renewal).await;
                        return Err(error.into());
                    }
                }

                // App scoping applies in both admission modes (issue #520):
                // an owned room is invisible to members of other
                // applications and to context-less connections, with the
                // same non-enumerating outcome as a missing room.
                if room
                    .application_id
                    .is_some_and(|owner| Some(owner) != client_app_id)
                {
                    Err(JoinRoomError::RoomNotFound)
                } else if !room.admits_join_password(password) {
                    // Join-password perimeter (issue #525): checked before
                    // anything else about the room leaks — name conflicts,
                    // capacity, session compatibility. A missing, mismatched,
                    // or stray (open-room) password share one non-enumerating
                    // outcome (issue #546).
                    Err(JoinRoomError::PasswordRequired)
                } else if room.is_banned(player_id) {
                    // Authority ban list (issue #525): room-scoped, in-memory,
                    // dies with the room.
                    Err(JoinRoomError::Banned)
                } else if let Err(reason) =
                    validation::validate_player_name_uniqueness(player_name, &room.players)
                {
                    Err(anyhow::anyhow!(reason).into())
                } else {
                    let effective_max_players = client_app_context
                        .as_ref()
                        .and_then(|app| app.max_players_per_room)
                        .map_or(room.max_players, |app_limit| {
                            room.max_players.min(app_limit)
                        });
                    if room.players.len() >= usize::from(effective_max_players) {
                        Err(JoinRoomError::RoomFull)
                    } else if room.lobby_state == LobbyState::Finalized
                        && self.active_session_plan(&room.id).is_some_and(|stored| {
                            !self.client_supports_sticky_plan(player_id, &stored)
                        })
                    {
                        // Running-session capability gate (issue #421): a
                        // finalized non-relay session runs one
                        // (topology, transport) pair every finalize-time
                        // member negotiated. Admitting a joiner that cannot
                        // run that pair would silently split the data path —
                        // its relayed `GameData` reaches the room, but P2P
                        // traffic between capable members never reaches it —
                        // so the joiner is rejected instead of seated.
                        // Relay-floored rooms store no sticky plan and stay
                        // open to everyone (the floor never closes).
                        self.metrics.increment_seat_fills_rejected_incompatible();
                        tracing::warn!(
                            %player_id,
                            room_id = %room.id,
                            "Rejected seat-fill: the room's running session requires \
                             capabilities this connection did not negotiate"
                        );
                        Err(JoinRoomError::SessionIncompatible)
                    } else {
                        let claimed_application =
                            room.application_id.is_none() && client_app_id.is_some();
                        let application_claim_rollback = if claimed_application {
                            client_app_id.map(|application_id| PendingApplicationClaimRollback {
                                application_id,
                            })
                        } else {
                            None
                        };
                        if let Some(app_id) = client_app_id {
                            if claimed_application {
                                if let Some(app_limit) =
                                    client_app_context.as_ref().and_then(|app| app.max_rooms)
                                {
                                    match self
                                        .acquire_application_room_cap_lock(app_id, app_limit, None)
                                        .await
                                    {
                                        Ok(guard) => {
                                            application_cap_lock = Some(guard);
                                        }
                                        Err(error) => {
                                            self.release_renewed_lock(&mut lock_renewal).await;
                                            return Err(error);
                                        }
                                    }
                                }
                                if let Err(error) =
                                    self.record_room_application(&room.id, app_id).await
                                {
                                    self.release_renewed_cap_lock(&mut application_cap_lock)
                                        .await;
                                    self.release_renewed_lock(&mut lock_renewal).await;
                                    return Err(error.into());
                                }
                                room.application_id = Some(app_id);
                            } else if room.application_id == Some(app_id) {
                                self.cache_room_application(&room.id, app_id);
                            }
                        }

                        let player_info = PlayerInfo {
                            id: *player_id,
                            name: player_name.to_string(),
                            is_authority: false,
                            is_ready: false,
                            // Wall clock (durable record): membership stamp
                            // on a durable room-state row.
                            connected_at: Some(jiff::Timestamp::now()),
                            connection_info: None,
                            // Room-state record (stored in the DB + `room.players`),
                            // not a wire snapshot: the v3 epoch is filled at
                            // snapshot-send time, so this stays `None`.
                            epoch: None,
                            seq: None,
                            sender_index: None,
                            region_id: room.region_id.clone(),
                            game_data_codecs: None,
                            game_data_format: None,
                        };

                        match self
                            .database
                            .add_player_to_room(&room.id, player_info.clone())
                            .await
                        {
                            Ok(true) => {
                                self.metrics.increment_rooms_joined();
                                self.metrics.increment_players_joined();
                                // A join is a new membership, and readiness
                                // belongs to a membership: drop any readiness
                                // this id left behind in an earlier one, which
                                // the membership filter on reads would otherwise
                                // reinstate.
                                self.room_coordinator
                                    .forget_player_ready(&room.id, player_id)
                                    .await;
                                // Same rule for the reconnection record of the
                                // dropped prior membership: a pending same-room
                                // record surviving this seat commit would merge
                                // its stale token/deadline/epoch into the next
                                // disconnect and destroy the token this join
                                // just issued. Claimed records (an in-flight
                                // token restore) and other-room records are
                                // left alone.
                                self.discard_pending_reconnection_in_room(player_id, &room.id)
                                    .await;
                                room.players.insert(*player_id, player_info);
                                Ok((
                                    room,
                                    RoomAdmissionKind::Existing {
                                        application_claim_rollback,
                                    },
                                ))
                            }
                            Ok(false) => {
                                if let Some(rollback) = application_claim_rollback.as_ref() {
                                    match self
                                        .rollback_or_queue_room_application_claim(
                                            &room.id, player_id, rollback,
                                        )
                                        .await
                                    {
                                        Ok(()) => Err(JoinRoomError::RoomFull),
                                        Err(error) => Err(error),
                                    }
                                } else {
                                    Err(JoinRoomError::RoomFull)
                                }
                            }
                            Err(error) => {
                                // A room deleted between the lane-held
                                // recheck above and this membership write
                                // (inactive-room GC) surfaces as a storage
                                // error here. Reclassify by re-checking
                                // existence so the client sees the accurate
                                // ROOM_NOT_FOUND wire code instead of
                                // ROOM_CREATION_FAILED; anything else stays
                                // internal.
                                let classified = if matches!(
                                    self.database.room_exists(&room.id).await,
                                    Ok(false)
                                ) {
                                    JoinRoomError::RoomNotFound
                                } else {
                                    JoinRoomError::Internal(error)
                                };
                                if let Some(rollback) = application_claim_rollback.as_ref() {
                                    match self
                                        .rollback_or_queue_room_application_claim(
                                            &room.id, player_id, rollback,
                                        )
                                        .await
                                    {
                                        Ok(()) => Err(classified),
                                        Err(rollback_error) => Err(rollback_error),
                                    }
                                } else {
                                    Err(classified)
                                }
                            }
                        }
                    }
                }
            }
            Ok(None) => {
                if self.is_draining() {
                    Err(JoinRoomError::ServerDraining)
                } else {
                    if let Some(app_limit) = client_app_context
                        .as_ref()
                        .and_then(|app| app.max_players_per_room)
                        .filter(|limit| max_players > *limit)
                    {
                        self.release_renewed_lock(&mut lock_renewal).await;
                        return Err(JoinRoomError::MaxPlayersPerApplicationExceeded(
                            MaxPlayersPerApplicationExceededError {
                                requested: max_players,
                                limit: app_limit,
                            },
                        ));
                    }

                    let creation_result = async {
                        if let (Some(app_id), Some(app_limit)) = (
                            client_app_id,
                            client_app_context.as_ref().and_then(|app| app.max_rooms),
                        ) {
                            application_cap_lock = Some(
                                self.acquire_application_room_cap_lock(app_id, app_limit, source_close)
                                    .await?,
                            );
                        }

                        let cap_lock_key = format!("game_room_cap:{game_name}");
                        game_cap_lock = Some(
                            self.acquire_room_cap_lock(
                                &cap_lock_key,
                                GAME_ROOM_CAP_LOCK_TTL,
                                source_close,
                            )
                            .await?,
                        );

                        if self.is_draining() {
                            return Err(JoinRoomError::ServerDraining);
                        }
                        let current_room_count = Self::wait_for_room_cap(
                            source_close,
                            self.database.get_game_room_count(game_name),
                        )
                        .await??;
                        if current_room_count >= self.config.max_rooms_per_game {
                            self.metrics.increment_room_cap_denials();
                            return Err(JoinRoomError::MaxRoomsPerGameExceeded(
                                MaxRoomsPerGameExceededError {
                                    game_name: game_name.to_string(),
                                    current: current_room_count,
                                    limit: self.config.max_rooms_per_game,
                                },
                            ));
                        }
                        // Server-wide ceiling (issue #518): in open mode an
                        // attacker minting many distinct game names otherwise
                        // faces no aggregate bound. Checked under a server-global
                        // lock so concurrent creations across games cannot
                        // overshoot, mirroring the per-game and per-app caps.
                        server_cap_lock = Some(
                            self.acquire_room_cap_lock(
                                "server_room_cap",
                                SERVER_ROOM_CAP_LOCK_TTL,
                                source_close,
                            )
                            .await?,
                        );

                        let total_room_count = Self::wait_for_room_cap(
                            source_close,
                            self.database.get_total_room_count(),
                        )
                        .await??;
                        if total_room_count >= self.config.max_rooms {
                            self.metrics.increment_room_cap_denials();
                            return Err(JoinRoomError::MaxRoomsExceeded(MaxRoomsExceededError {
                                current: total_room_count,
                                limit: self.config.max_rooms,
                            }));
                        }

                        let relay_type = self.resolve_relay_type(game_name);
                        let region_id = self.region_id().to_string();
                        // Creation-time join password (issue #525): the room
                        // is born sealed — storage creates and seals under one
                        // insert — so neither a seated joiner (serialized by
                        // this join's room-code lock) nor a spectator (which
                        // resolves by code) can observe an unlocked row.
                        let creation_password = password.map(RoomPasswordCredential::new);
                        let sealed_creation = creation_password.is_some();
                        // A ready count can return in the same poll that
                        // requests close. Order the write admission against
                        // close, then own storage and publication or rollback.
                        if source_close.is_some_and(|close| close.commit_if_open(|| ()).is_none()) {
                            return Err(JoinRoomError::ConnectionClosed);
                        }
                        let creation_owner = PendingRoomCreation::new(Arc::clone(&self.metrics));
                        let room = match self
                            .database
                            .create_pending_room_owned_classified(
                                game_name.to_string(),
                                Some(room_code.to_string()),
                                max_players,
                                supports_authority,
                                *player_id,
                                relay_type,
                                region_id,
                                client_app_id,
                                creation_password,
                                creation_owner.clone(),
                            )
                            .await
                        {
                            Ok(room) => room,
                            Err(error @ CreateRoomError::RoomCodeCollision { .. }) => {
                                if matches!(admission_intent, RoomAdmissionIntent::CreateOnly) {
                                    return Err(JoinRoomError::RoomCodeCollision);
                                }
                                return Err(anyhow::Error::new(error).into());
                            }
                            Err(CreateRoomError::Storage(error)) => {
                                // A source-compatible adapter may still expose
                                // uniqueness races through its legacy untyped
                                // `create_room` result. For automatic creation,
                                // confirm whether the candidate became occupied
                                // before treating that error as unrelated
                                // storage failure. Explicit requests retain the
                                // adapter's original error semantics.
                                //
                                // A password-protected creation never adopts
                                // (nor leaves behind) a committed-but-unsealed
                                // row, for either admission intent: the write
                                // may have committed through a non-atomic
                                // adapter that then returned an error, and
                                // handing out or keeping an unlocked room where
                                // the creator asked for a protected one would
                                // break the seal-from-birth contract
                                // (issue #525).
                                if sealed_creation {
                                    if let Ok(Some(ambiguous_room)) =
                                        self.database.get_room(game_name, room_code).await
                                    {
                                        if ambiguous_room.players.contains_key(player_id)
                                            && ambiguous_room.password.is_none()
                                        {
                                            tracing::error!(
                                                room_id = %ambiguous_room.id,
                                                %room_code,
                                                "Ambiguous commit produced an unsealed room for a password-protected creation; rolling it back instead of adopting it"
                                            );
                                            // Roll the orphaned row back like the
                                            // drain branch: the join fails, so
                                            // nothing legitimate is seated, and
                                            // an unlocked room must not linger as
                                            // the artifact of a refused
                                            // "protected" creation.
                                            match self
                                                .database
                                                .delete_room(&ambiguous_room.id)
                                                .await
                                            {
                                                Ok(true) => {
                                                    self.metrics.add_rooms_deleted(1);
                                                }
                                                Ok(false) => tracing::warn!(
                                                    room_id = %ambiguous_room.id,
                                                    "Unsealed ambiguous room vanished during rollback"
                                                ),
                                                Err(delete_error) => {
                                                    tracing::error!(
                                                        room_id = %ambiguous_room.id,
                                                        %delete_error,
                                                        "Failed to roll back the unsealed ambiguous room"
                                                    );
                                                    if let Err(mark_error) = self
                                                        .database
                                                        .abandon_room(&ambiguous_room.id, player_id)
                                                        .await
                                                    {
                                                        tracing::error!(room_id = %ambiguous_room.id, %mark_error, "Failed to mark unsealed room for deletion");
                                                    }
                                                }
                                            }
                                            return Err(error.into());
                                        }
                                    }
                                }
                                if matches!(admission_intent, RoomAdmissionIntent::CreateOnly) {
                                    if let Ok(Some(room)) =
                                        self.database.get_room(game_name, room_code).await
                                    {
                                        if room.players.contains_key(player_id) {
                                            // The write may have committed even
                                            // though the legacy adapter returned
                                            // an error (for example, transport
                                            // loss after acknowledgement). Adopt
                                            // that exact creator-owned result so
                                            // retrying cannot orphan a room or
                                            // consume quota twice. A sealless row
                                            // under a sealed creation was already
                                            // refused and rolled back above.
                                            room
                                        } else {
                                            return Err(JoinRoomError::RoomCodeCollision);
                                        }
                                    } else {
                                        return Err(error.into());
                                    }
                                } else {
                                    return Err(error.into());
                                }
                            }
                        };

                        if self.is_draining() {
                            creation_owner.record_creator_left();
                            match self.database.delete_room(&room.id).await {
                                Ok(true) => {
                                    self.metrics.add_rooms_deleted(1);
                                }
                                Ok(false) => {
                                    tracing::warn!(
                                        room_id = %room.id,
                                        "Room created during shutdown drain was already absent during rollback"
                                    );
                                }
                                Err(error) => {
                                    tracing::error!(
                                        room_id = %room.id,
                                        %error,
                                        "Failed to roll back room created during shutdown drain"
                                    );
                                    if let Err(mark_error) =
                                        self.database.abandon_room(&room.id, player_id).await
                                    {
                                        tracing::error!(room_id = %room.id, %mark_error, "Failed to mark drained room for deletion");
                                    }
                                    return Err(error.into());
                                }
                            }
                            return Err(JoinRoomError::ServerDraining);
                        }

                        Ok((room, creation_owner))
                    }
                    .await;

                    match creation_result {
                        Ok((mut room, creation_owner)) => {
                            // The database generates a new room id, so no other
                            // room-scoped publisher can address its lane before
                            // creation. Retain the lane through routing and
                            // lifecycle publication.
                            room_event_guard = Some(
                                self.message_coordinator
                                    .lock_room_event_mutation(&room.id)
                                    .await,
                            );
                            creation_owner.record_inserted();
                            if let Some(app_id) = client_app_id {
                                self.cache_room_application(&room.id, app_id);
                            }
                            let admission_kind = RoomAdmissionKind::Created {
                                application_claim_rollback: client_app_id.map(|application_id| {
                                    PendingApplicationClaimRollback { application_id }
                                }),
                                creation_owner,
                            };
                            // A positive deployment cap must be durable before
                            // this creator can publish a join. The room-code
                            // lock blocks spectators until this write and the
                            // room gate protects the ensuing admission.
                            let spectator_cap = self.default_max_spectators(max_players);
                            // Storage can panic after it inserts a pending room.
                            // At this point the outer join supervisor has no
                            // room ID. Repair here, then return a failure so
                            // the creation lock releases normally.
                            let setup = AssertUnwindSafe(async {
                                if spectator_cap.is_some() || room.max_spectators.is_some() {
                                    self.database
                                        .set_room_max_spectators(&room.id, spectator_cap)
                                        .await?;
                                }
                                if !self
                                    .database
                                    .update_player_name(&room.id, player_id, player_name)
                                    .await?
                                {
                                    anyhow::bail!("Creator name update found no roster row");
                                }
                                Ok::<(), anyhow::Error>(())
                            })
                            .catch_unwind()
                            .await;
                            match setup {
                                Ok(Ok(())) => {
                                    room.max_spectators = spectator_cap;
                                    if let Some(creator_info) = room.players.get_mut(player_id) {
                                        creator_info.name = player_name.to_string();
                                    }
                                    Ok((room, admission_kind))
                                }
                                Ok(Err(error)) => {
                                    tracing::warn!(%player_id, room_id = %room.id, %error, "Failed to prepare room creator");
                                    self.rollback_unpublished_player_admission(
                                        room.id,
                                        *player_id,
                                        admission_kind,
                                        "creator_setup_failed",
                                    )
                                    .await;
                                    Err(JoinRoomError::Internal(error))
                                }
                                Err(_panic) => {
                                    tracing::error!(%player_id, room_id = %room.id, "Creator setup panicked");
                                    self.rollback_unpublished_player_admission(
                                        room.id,
                                        *player_id,
                                        admission_kind,
                                        "creator_setup_panicked",
                                    )
                                    .await;
                                    Err(JoinRoomError::Internal(anyhow::anyhow!(
                                        "Creator setup panicked"
                                    )))
                                }
                            }
                        }
                        Err(error) => Err(error),
                    }
                }
            }
            Err(e) => Err(e.into()),
        };

        self.release_renewed_cap_lock(&mut server_cap_lock).await;
        self.release_renewed_cap_lock(&mut game_cap_lock).await;
        self.release_renewed_cap_lock(&mut application_cap_lock)
            .await;
        let (room, admission_kind) = match result {
            Ok(value) => value,
            Err(error) => {
                self.release_renewed_lock(&mut lock_renewal).await;
                return Err(error);
            }
        };
        let creation_lock = if matches!(admission_kind, RoomAdmissionKind::Created { .. }) {
            Some(lock_renewal)
        } else {
            self.release_renewed_lock(&mut lock_renewal).await;
            None
        };
        let guard = room_event_guard.ok_or_else(|| {
            anyhow::anyhow!("successful room admission lost its room publication guard")
        })?;
        // Per-session protocol attribution (issue #766): record the joining
        // member's negotiated protocol version into the session's add-only
        // version set. Creator and joiner both commit through this admission,
        // so this is the one player seam; a record for a room removed between
        // admission and attribution simply no longer exists.
        if let Some(records) = self.session_records() {
            records
                .record_member_protocol_version(&room.id, self.client_protocol_version(player_id));
        }
        Ok((room, guard, admission_kind, creation_lock))
    }

    /// Release a distributed lock and account every non-success outcome.
    ///
    /// `Ok(false)` means this caller's handle had already gone stale (its lease
    /// expired or the key moved on), and an `Err` means the release itself
    /// failed. Neither outcome confirms release of an active lease owned by
    /// this caller, so both count as release failures.
    pub(super) async fn release_lock_accounted(&self, lock: &LockHandle) {
        match self.distributed_lock.release(lock).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    key = %lock.key,
                    "Attempted to release a stale distributed-lock handle (lease expired, key absent, or held by another token)"
                );
                self.metrics.increment_distributed_lock_release_failures();
            }
            Err(error) => {
                tracing::warn!(key = %lock.key, %error, "Failed to release distributed lock");
                self.metrics.increment_distributed_lock_release_failures();
            }
        }
    }

    /// Wrap a freshly acquired lock handle in a lease-renewal guard so the
    /// lease cannot expire while its critical section stalls (issue #550).
    pub(super) fn keep_lock_renewed(
        &self,
        handle: LockHandle,
        ttl: std::time::Duration,
    ) -> LeaseRenewalGuard {
        crate::distributed::keep_lease_renewed(
            Arc::clone(&self.distributed_lock),
            handle,
            ttl,
            Arc::clone(&self.metrics),
        )
    }

    /// The effective coordination-lock TTL: `default` in production, or a
    /// test's per-instance override (`coordination_lock_ttl_override_ms_for_test`).
    /// The override exists so the #550 stalled-hold pins can outlast a raw TTL
    /// in milliseconds instead of real-sleeping past the production 10 s lease,
    /// which red-waved the weekly mutation baseline against the mutants
    /// profile's 10 s hang budget (issue #604).
    pub(super) fn coordination_lock_ttl(&self, default: Duration) -> Duration {
        #[cfg(test)]
        {
            let millis = self
                .coordination_lock_ttl_override_ms
                .load(std::sync::atomic::Ordering::Relaxed);
            if millis != 0 {
                return Duration::from_millis(millis);
            }
        }
        default
    }

    /// Stop the lease renewal, then release the lock with accounting.
    ///
    /// Stopping the renewal first prevents a final tick from extending — and
    /// then reporting a phantom loss on — a lease this caller is surrendering.
    pub(super) async fn release_renewed_lock(&self, renewal: &mut LeaseRenewalGuard) {
        renewal.stop_renewal();
        self.release_lock_accounted(renewal.handle()).await;
    }

    async fn release_renewed_cap_lock(&self, cap_lock: &mut Option<LeaseRenewalGuard>) {
        if let Some(renewal) = cap_lock.as_mut() {
            self.release_renewed_lock(renewal).await;
        }
        *cap_lock = None;
    }

    async fn release_join_creation_lock(
        &self,
        shared: &Arc<std::sync::Mutex<Option<LeaseRenewalGuard>>>,
    ) {
        let mut lock = shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        self.release_renewed_cap_lock(&mut lock).await;
    }

    async fn wait_for_room_cap<T>(
        source_close: Option<&ConnectionCloseSignal>,
        work: impl std::future::Future<Output = T>,
    ) -> Result<T, JoinRoomError> {
        match source_close {
            Some(close) => close
                .while_open(work)
                .await
                .ok_or(JoinRoomError::ConnectionClosed),
            None => Ok(work.await),
        }
    }

    async fn acquire_room_cap_lock(
        &self,
        key: &str,
        ttl: Duration,
        source_close: Option<&ConnectionCloseSignal>,
    ) -> Result<LeaseRenewalGuard, JoinRoomError> {
        let ttl = self.coordination_lock_ttl(ttl);
        let handle = Self::wait_for_room_cap(source_close, self.distributed_lock.acquire(key, ttl))
            .await?
            .map_err(|error| {
                tracing::error!(%key, %error, "Failed to acquire room-cap lock");
                self.metrics.increment_room_cap_lock_failures();
                JoinRoomError::Internal(error)
            })?;
        self.metrics.increment_room_cap_lock_acquisitions();
        Ok(self.keep_lock_renewed(handle, ttl))
    }

    async fn acquire_application_room_cap_lock(
        &self,
        app_id: uuid::Uuid,
        app_limit: u32,
        source_close: Option<&ConnectionCloseSignal>,
    ) -> Result<LeaseRenewalGuard, JoinRoomError> {
        let cap_lock_key = format!("application_room_cap:{app_id}");
        // The renewal guard must be alive before the enforcement read below:
        // the whole point of this lock (issue #550) is that the cap count is
        // decided under a live lease, so a stalled storage read cannot let a
        // second claimer acquire the expired key and pass the same check.
        let mut cap_lock = self
            .acquire_room_cap_lock(&cap_lock_key, APPLICATION_ROOM_CAP_LOCK_TTL, source_close)
            .await?;
        let count = Self::wait_for_room_cap(
            source_close,
            self.database.get_application_room_count(&app_id),
        )
        .await;
        let current = match count {
            Ok(Ok(current)) => current,
            Ok(Err(error)) => {
                tracing::error!(%app_id, %error, "Failed to count application rooms");
                self.release_renewed_lock(&mut cap_lock).await;
                return Err(JoinRoomError::Internal(error));
            }
            Err(closed) => {
                self.release_renewed_lock(&mut cap_lock).await;
                return Err(closed);
            }
        };
        let limit = usize::try_from(app_limit).unwrap_or(usize::MAX);
        if current >= limit {
            self.release_renewed_lock(&mut cap_lock).await;
            return Err(JoinRoomError::MaxRoomsPerApplicationExceeded(
                MaxRoomsPerApplicationExceededError { current, limit },
            ));
        }
        Ok(cap_lock)
    }

    pub(super) async fn rollback_room_application_claim_if_unchanged(
        &self,
        room_id: &RoomId,
        rollback: &PendingApplicationClaimRollback,
    ) -> Result<(), JoinRoomError> {
        if self
            .database
            .clear_room_application_id_if_matches(room_id, rollback.application_id)
            .await?
        {
            self.room_applications.remove(room_id);
        }
        Ok(())
    }

    pub(super) fn mark_pending_room_application_claim_adopted(
        &self,
        room_id: RoomId,
        application_id: uuid::Uuid,
    ) {
        for mut entry in self.pending_durable_player_detaches.iter_mut() {
            if entry.key().0 == room_id
                && entry
                    .value()
                    .as_ref()
                    .is_some_and(|rollback| rollback.application_id == application_id)
            {
                *entry.value_mut() = None;
            }
        }
    }

    async fn rollback_or_queue_room_application_claim(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        rollback: &PendingApplicationClaimRollback,
    ) -> Result<(), JoinRoomError> {
        match self
            .rollback_room_application_claim_if_unchanged(room_id, rollback)
            .await
        {
            Ok(()) => Ok(()),
            Err(error) => {
                self.pending_durable_player_detaches
                    .insert((*room_id, *player_id), Some(rollback.clone()));
                Err(error)
            }
        }
    }

    async fn join_would_create_room_while_draining(
        &self,
        game_name: &str,
        room_code: Option<&str>,
    ) -> bool {
        if !self.is_draining() {
            return false;
        }

        let Some(room_code) = room_code else {
            return true;
        };

        if validation::validate_room_code_with_config(room_code, &self.protocol_config).is_err() {
            return false;
        }

        let room_code = room_code.to_uppercase();
        matches!(
            self.database.get_room(game_name, &room_code).await,
            Ok(None)
        )
    }

    async fn reject_join_for_shutdown_drain(
        &self,
        player_id: &PlayerId,
        operation_id: Option<crate::protocol::RoomOperationId>,
    ) {
        // Charged like every polite per-frame reply (issue #518): the drain
        // grace window must not let a join flood buy unbounded refusals.
        if !self.connection_manager.charge_error_reply(player_id).await {
            return;
        }
        match self
            .message_coordinator
            .try_send_to_player(
                player_id,
                Arc::new(
                    (ServerMessage::RoomJoinFailed {
                        reason: "Server is draining for shutdown".to_string(),
                        error_code: Some(crate::protocol::ErrorCode::ServerDraining),
                    })
                    .correlate_room_operation(operation_id),
                ),
            )
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                tracing::debug!(
                    %player_id,
                    "Shutdown drain room-creation rejection was not queued"
                );
            }
            Err(err) => {
                tracing::debug!(
                    %player_id,
                    error = %err,
                    "Shutdown drain room-creation rejection failed"
                );
            }
        }
    }
}
