use std::borrow::Cow;
use std::sync::Arc;

use crate::coordination::{CloseReason, ConnectionCloseSignal, RoomEventMutationGuard};
use crate::database::UpdateRoomCodeError;
use crate::protocol::{
    ErrorCode, PlayerId, Room, RoomId, RoomOperationId, RoomOperationResult,
    RoomPasswordCredential, ServerMessage,
};

use super::room_service::ROOM_JOIN_LOCK_TTL;
use super::{ClientLifecycle, EnhancedGameServer};

/// Maximum fresh-code candidates tried per `RegenerateRoomCode` request.
/// Matches the generated-room-code creation retry budget
/// (`GENERATED_ROOM_CODE_MAX_ATTEMPTS`).
const REGENERATED_ROOM_CODE_MAX_ATTEMPTS: u8 = 8;

/// Validated target context for a seat-targeting moderation operation
/// (`KickPlayer`, `BanPlayer`).
struct ModerationTarget {
    room_id: RoomId,
    /// Whether the target's durable row is currently seated (a
    /// disconnected-but-pending seat is still valid to evict).
    target_seated_in_row: bool,
    target_lifecycle_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    /// The acting authority's lifecycle gate, held across validation and
    /// every durable removal write so the authority's own
    /// disconnect/leave processing cannot interleave with the removal it
    /// authorized. Released before the best-effort close request and
    /// terminal result, both of which tolerate a vanished authority.
    authority_lifecycle_guard: tokio::sync::OwnedMutexGuard<()>,
}

type ModerationResolution =
    std::result::Result<Option<ModerationTarget>, (&'static str, ErrorCode)>;

#[derive(Clone, Copy, Debug)]
enum PlayerEviction {
    Kick,
    Ban,
}

impl EnhancedGameServer {
    /// Handle an authority-initiated `KickPlayer` room operation (v3 only,
    /// issue #525).
    ///
    /// Only the room's designated authority may kick, the target must be a
    /// seated member — or this room's pending-record holder — other than
    /// the sender. The removal itself reuses the
    /// ordinary departure machinery (`leave_room_locked`), so the target's
    /// seat receives exactly the same durable removal, reconnection-token
    /// discard, unrouted terminal watermark, and sequenced replay-recorded
    /// `PlayerLeft` broadcast as any other departure — a kicked seat is never
    /// reconnectable. A target still routed in this room closes with the
    /// dedicated `4007 kicked` close code after a best-effort farewell
    /// `Error` frame; a target whose live route is in another room — a
    /// seated route or a spectator session — loses only the residue row or
    /// the tombstoned record, and its live connection stays open.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(super) async fn handle_kick_player_operation(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        target_id: PlayerId,
    ) {
        self.handle_kick_player_from_lifecycle(authority_id, operation_id, target_id, None)
            .await;
    }

    pub(super) async fn handle_kick_player_from_lifecycle(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        target_id: PlayerId,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
        self.handle_player_eviction(
            authority_id,
            operation_id,
            target_id,
            source_lifecycle,
            PlayerEviction::Kick,
        )
        .await;
    }

    async fn handle_player_eviction(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        target_id: PlayerId,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
        eviction: PlayerEviction,
    ) {
        let routed = source_lifecycle.is_some();
        let Some(lifecycle) =
            source_lifecycle.or_else(|| self.connection_manager.client_lifecycle(authority_id))
        else {
            return;
        };
        let server = Arc::clone(self);
        let authority_id = *authority_id;
        let task = tokio::spawn(async move {
            server
                .evict_player_owned(
                    &authority_id,
                    operation_id,
                    target_id,
                    lifecycle,
                    eviction,
                    routed,
                )
                .await;
        });
        if let Err(error) = task.await {
            tracing::error!(%authority_id, %target_id, ?eviction, %error, "Player eviction transaction failed");
        }
    }

    async fn evict_player_owned(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        target_id: PlayerId,
        lifecycle: Arc<ClientLifecycle>,
        eviction: PlayerEviction,
        refresh_activity_on_accept: bool,
    ) {
        let Some(close) = self
            .connection_manager
            .close_signal_for_lifecycle(authority_id, &lifecycle)
        else {
            return;
        };
        let Some((moderation_lifecycle_guard, resolved)) = close
            .while_open(async {
                let guard = self.lock_moderation_players(*authority_id, target_id).await;
                let resolved = self
                    .resolve_kick_style_target(authority_id, &target_id, &lifecycle)
                    .await;
                (guard, resolved)
            })
            .await
        else {
            return;
        };
        let Some(ModerationTarget {
            room_id,
            target_seated_in_row,
            target_lifecycle_guard,
            authority_lifecycle_guard,
        }) = (match resolved {
            Ok(target) => target,
            Err((message, code)) => {
                drop(moderation_lifecycle_guard);
                #[cfg(all(test, signal_fish_repository_tests))]
                if matches!(eviction, PlayerEviction::Kick) {
                    if let Some((_, pause)) =
                        super::moderation_tests::KICK_REFUSAL_PAUSES.remove(authority_id)
                    {
                        pause.reached.notify_one();
                        pause.release.notified().await;
                    }
                }
                let Some(refusal_guard) =
                    close.while_open(Arc::clone(&lifecycle).lock_owned()).await
                else {
                    return;
                };
                if close.commit_if_open(|| ()).is_none()
                    || lifecycle.player_id() != *authority_id
                    || !self
                        .connection_manager
                        .lifecycle_matches(authority_id, &lifecycle)
                {
                    return;
                }
                self.fail_operation(
                    authority_id,
                    operation_id,
                    message,
                    code,
                    &close,
                    refusal_guard,
                )
                .await;
                return;
            }
        })
        else {
            return;
        };

        let admission = async {
            #[cfg(test)]
            self.pause_after_moderation_resolve_for_test().await;
            self.lock_moderation_eviction(&room_id, &target_id, target_lifecycle_guard)
                .await
        };
        let Some(guards) = close.while_open(admission).await else {
            return;
        };
        // Close and room admission choose one order. Once admitted, this
        // owned task must finish even if socket dispatch stops observing it.
        let Some((room_event_guard, target_lifecycle_guard)) = close.commit_if_open(|| guards)
        else {
            return;
        };
        if matches!(eviction, PlayerEviction::Ban) {
            // One room gate covers the ban, the eviction, and any kick
            // tombstone. A failed ban write must leave the target in place.
            if let Err(error) = self.database.set_room_ban(&room_id, &target_id, true).await {
                tracing::error!(
                    %authority_id, %target_id, %room_id, %error,
                    "Ban failed to persist; refusing the eviction"
                );
                drop(room_event_guard);
                drop(target_lifecycle_guard);
                drop(moderation_lifecycle_guard);
                self.fail_operation(
                    authority_id,
                    operation_id,
                    "Failed to ban the player",
                    ErrorCode::StorageError,
                    &close,
                    authority_lifecycle_guard,
                )
                .await;
                return;
            }
            tracing::info!(
                authority = %authority_id, player_id = %target_id, %room_id,
                "Authority banned a player from the room"
            );
        }
        self.evict_member_by_authority(
            authority_id,
            &target_id,
            room_id,
            target_seated_in_row,
            eviction,
            room_event_guard,
        )
        .await;
        drop(target_lifecycle_guard);
        drop(moderation_lifecycle_guard);

        // Accepted routed evictions refresh the authority's liveness while
        // its lifecycle guard is still held (#2177).
        if refresh_activity_on_accept {
            self.refresh_client_activity_while_open(authority_id, Some(&close))
                .await;
        }
        let result = match eviction {
            PlayerEviction::Kick => {
                self.metrics.increment_room_kicks();
                RoomOperationResult::PlayerKicked {
                    player_id: target_id,
                }
            }
            PlayerEviction::Ban => {
                self.metrics.increment_room_bans();
                RoomOperationResult::PlayerBanned {
                    player_id: target_id,
                }
            }
        };
        let _ = self
            .send_room_setting_reply(
                authority_id,
                &close,
                ServerMessage::RoomOperationResult {
                    operation_id,
                    result: Box::new(result),
                },
                authority_lifecycle_guard,
            )
            .await;
    }

    /// Handle an authority-initiated `BanPlayer` room operation (v3 only,
    /// issue #525).
    ///
    /// The target is validated and evicted exactly as by `KickPlayer`, and —
    /// before the eviction — recorded on the room's in-memory ban list, so
    /// the player id cannot rejoin this room (seated or spectator) for the
    /// room's remaining lifetime. The ban write is serialized behind the
    /// room mutation gate ahead of the removal, so a concurrent admission
    /// cannot slip in between the ban decision and the eviction.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(super) async fn handle_ban_player_operation(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        target_id: PlayerId,
    ) {
        self.handle_ban_player_from_lifecycle(authority_id, operation_id, target_id, None)
            .await;
    }

    pub(super) async fn handle_ban_player_from_lifecycle(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        target_id: PlayerId,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
        self.handle_player_eviction(
            authority_id,
            operation_id,
            target_id,
            source_lifecycle,
            PlayerEviction::Ban,
        )
        .await;
    }

    /// Handle an authority-initiated `UnbanPlayer` room operation (v3 only,
    /// issue #525).
    ///
    /// Lifts a room ban so the named player id may join again. Idempotent:
    /// lifting a ban that is not set succeeds.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(super) async fn handle_unban_player_operation(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        target_id: PlayerId,
    ) {
        self.handle_unban_player_from_lifecycle(authority_id, operation_id, target_id, None)
            .await;
    }

    pub(super) async fn handle_unban_player_from_lifecycle(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        target_id: PlayerId,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
        let routed = source_lifecycle.is_some();
        let Some(lifecycle) =
            source_lifecycle.or_else(|| self.connection_manager.client_lifecycle(authority_id))
        else {
            return;
        };
        let Some(close) = self
            .connection_manager
            .close_signal_for_lifecycle(authority_id, &lifecycle)
        else {
            return;
        };
        let server = Arc::clone(self);
        let authority_id = *authority_id;
        let source_close = close.clone();
        let task = tokio::spawn(async move {
            server
                .unban_player_owned(
                    &authority_id,
                    operation_id,
                    target_id,
                    lifecycle,
                    source_close,
                    routed,
                )
                .await;
        });
        if let Some(Err(error)) = close.while_open(task).await {
            tracing::error!(%authority_id, %error, "Unban transaction failed");
        }
    }

    /// Retain source order through the decision and reply while this socket is open.
    async fn unban_player_owned(
        &self,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        target_id: PlayerId,
        lifecycle: Arc<ClientLifecycle>,
        close: ConnectionCloseSignal,
        refresh_activity_on_accept: bool,
    ) {
        let Some(authority_lifecycle_guard) = close.while_open(lifecycle.lock()).await else {
            return;
        };
        if lifecycle.player_id() != *authority_id
            || !self
                .connection_manager
                .lifecycle_matches(authority_id, &lifecycle)
        {
            return;
        }

        let Some(result) = self
            .unban_player_in_room(authority_id, &target_id, &close)
            .await
        else {
            return;
        };
        let message = match result {
            Ok(()) => {
                if refresh_activity_on_accept {
                    self.refresh_client_activity_while_open(authority_id, Some(&close))
                        .await;
                }
                ServerMessage::RoomOperationResult {
                    operation_id,
                    result: Box::new(RoomOperationResult::PlayerUnbanned {
                        player_id: target_id,
                    }),
                }
            }
            Err((message, code)) => {
                if close
                    .while_open(self.connection_manager.charge_error_reply(authority_id))
                    .await
                    != Some(true)
                {
                    return;
                }
                ServerMessage::room_operation_failed(operation_id, message, Some(code))
            }
        };
        if let Err(error) = self
            .send_room_setting_reply(authority_id, &close, message, authority_lifecycle_guard)
            .await
        {
            tracing::warn!(%authority_id, %error, "Unban reply delivery failed");
        }
    }

    async fn unban_player_in_room(
        &self,
        authority_id: &PlayerId,
        target_id: &PlayerId,
        close: &ConnectionCloseSignal,
    ) -> Option<Result<(), (&'static str, ErrorCode)>> {
        let Some(room_id) = close.while_open(self.get_client_room(authority_id)).await? else {
            return Some(Err(("Not currently in a room", ErrorCode::NotInRoom)));
        };
        // Keep the room gate across the role check and the write.
        let guard = close
            .while_open(self.message_coordinator.lock_room_event_mutation(&room_id))
            .await?;
        if let Err(refusal) = close
            .while_open(self.check_room_authority(authority_id, &room_id))
            .await?
        {
            return Some(Err(refusal));
        }

        // Order admission against close. An admitted storage write must finish.
        let guard = close.commit_if_open(|| guard)?;
        #[cfg(all(test, signal_fish_repository_tests))]
        super::moderation_tests::pause_room_setting_write_for_test(authority_id).await;
        let applied = self.database.set_room_ban(&room_id, target_id, false).await;
        drop(guard);
        if let Err(error) = applied {
            tracing::error!(%authority_id, %target_id, %room_id, %error, "Unban failed to persist");
            return Some(Err(("Failed to lift the ban", ErrorCode::StorageError)));
        }

        tracing::info!(
            authority = %authority_id,
            player_id = %target_id,
            room_id = %room_id,
            "Authority lifted a room ban"
        );
        self.metrics.increment_room_unbans();
        Some(Ok(()))
    }

    /// Handle an authority-initiated `SetRoomAccess` room operation (v3
    /// only, issue #525).
    ///
    /// `Some(password)` seals the room behind a hashed join password; `None`
    /// reopens it. Current members and their reconnection tokens are
    /// unaffected; so is a pending reconnection record armed before the
    /// seal — restore is a resumption of a prior membership, not a fresh
    /// admission, so the password perimeter does not apply to it (a ban is
    /// the tool that refuses restores). The plaintext password is hashed
    /// once here and never logged, echoed, or persisted.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(super) async fn handle_set_room_access_operation(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        password: Option<String>,
    ) {
        self.handle_set_room_access_from_lifecycle(authority_id, operation_id, password, None)
            .await;
    }

    pub(super) async fn handle_set_room_access_from_lifecycle(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        password: Option<String>,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
        let routed = source_lifecycle.is_some();
        let Some(lifecycle) =
            source_lifecycle.or_else(|| self.connection_manager.client_lifecycle(authority_id))
        else {
            return;
        };
        let Some(close) = self
            .connection_manager
            .close_signal_for_lifecycle(authority_id, &lifecycle)
        else {
            return;
        };
        let server = Arc::clone(self);
        let authority_id = *authority_id;
        let source_close = close.clone();
        let task = tokio::spawn(async move {
            server
                .set_room_access_owned(
                    &authority_id,
                    operation_id,
                    password,
                    lifecycle,
                    source_close,
                    routed,
                )
                .await;
        });
        if let Some(Err(error)) = close.while_open(task).await {
            tracing::error!(%authority_id, %error, "Room setting transaction failed");
        }
    }

    /// Retain the source lifecycle through the stored decision and correlated reply.
    async fn set_room_access_owned(
        &self,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        password: Option<String>,
        lifecycle: Arc<ClientLifecycle>,
        close: ConnectionCloseSignal,
        refresh_activity_on_accept: bool,
    ) {
        let Some(authority_lifecycle_guard) = close.while_open(lifecycle.lock()).await else {
            return;
        };
        if lifecycle.player_id() != *authority_id
            || !self
                .connection_manager
                .lifecycle_matches(authority_id, &lifecycle)
        {
            return;
        }

        let Some(result) = self
            .set_room_access_in_room(authority_id, password.as_deref(), &close)
            .await
        else {
            return;
        };
        let message = match result {
            Ok(requires_password) => {
                if refresh_activity_on_accept {
                    self.refresh_client_activity_while_open(authority_id, Some(&close))
                        .await;
                }
                ServerMessage::RoomOperationResult {
                    operation_id,
                    result: Box::new(RoomOperationResult::RoomAccessUpdated { requires_password }),
                }
            }
            Err((message, code)) => {
                if close
                    .while_open(self.connection_manager.charge_error_reply(authority_id))
                    .await
                    != Some(true)
                {
                    return;
                }
                ServerMessage::room_operation_failed(operation_id, message, Some(code))
            }
        };
        if let Err(error) = self
            .send_room_setting_reply(authority_id, &close, message, authority_lifecycle_guard)
            .await
        {
            tracing::warn!(%authority_id, %error, "Room access reply delivery failed");
        }
    }

    async fn set_room_access_in_room(
        &self,
        authority_id: &PlayerId,
        password: Option<&str>,
        close: &ConnectionCloseSignal,
    ) -> Option<Result<bool, (Cow<'static, str>, ErrorCode)>> {
        let Some(room_id) = close.while_open(self.get_client_room(authority_id)).await? else {
            return Some(Err((
                "Not currently in a room".into(),
                ErrorCode::NotInRoom,
            )));
        };
        if !Room::is_valid_room_password(password) {
            return Some(Err((
                format!(
                    "The room password must be non-empty and at most {} bytes",
                    crate::protocol::MAX_ROOM_PASSWORD_LENGTH
                )
                .into(),
                ErrorCode::InvalidInput,
            )));
        }

        // Join, spectator admission, and role changes share this room gate.
        let guard = close
            .while_open(self.message_coordinator.lock_room_event_mutation(&room_id))
            .await?;
        if let Err((message, code)) = close
            .while_open(self.check_room_authority(authority_id, &room_id))
            .await?
        {
            return Some(Err((message.into(), code)));
        }

        // Order admission against close. Keep the room gate until storage returns.
        let guard = close.commit_if_open(|| guard)?;
        #[cfg(all(test, signal_fish_repository_tests))]
        super::moderation_tests::pause_room_setting_write_for_test(authority_id).await;
        let credential = password.map(RoomPasswordCredential::new);
        let applied = self.database.set_room_password(&room_id, credential).await;
        drop(guard);
        if let Err(error) = applied {
            tracing::error!(
                %authority_id,
                %room_id,
                %error,
                "Room access update failed to persist"
            );
            return Some(Err((
                "Failed to update room access".into(),
                ErrorCode::StorageError,
            )));
        }

        let requires_password = password.is_some();
        tracing::info!(
            authority = %authority_id,
            room_id = %room_id,
            requires_password,
            "Authority updated the room's join password"
        );
        Some(Ok(requires_password))
    }

    /// Keep source order while open and finish delivery accounting after close.
    pub(super) async fn send_room_setting_reply<G>(
        &self,
        player_id: &PlayerId,
        close: &ConnectionCloseSignal,
        message: ServerMessage,
        lifecycle_guard: G,
    ) -> anyhow::Result<()> {
        self.send_moderation_replies(player_id, close, std::iter::once(message), lifecycle_guard)
            .await
    }

    /// Send ordered moderation replies while the source lifecycle stays held.
    async fn send_moderation_replies<G, I>(
        &self,
        player_id: &PlayerId,
        close: &ConnectionCloseSignal,
        messages: I,
        lifecycle_guard: G,
    ) -> anyhow::Result<()>
    where
        I: IntoIterator<Item = ServerMessage> + Send + 'static,
        I::IntoIter: Send + 'static,
    {
        if close.requested_reason().is_some() {
            drop(lifecycle_guard);
            return Ok(());
        }
        let coordinator = Arc::clone(&self.message_coordinator);
        let socket_close = close.clone();
        let recipient = *player_id;
        let mut reply = Box::pin(async move {
            for message in messages {
                if socket_close.requested_reason().is_some() {
                    return Ok(());
                }
                coordinator
                    .send_to_player_on_socket(&recipient, &socket_close, Arc::new(message))
                    .await?;
            }
            Ok(())
        });
        match close.while_open(&mut reply).await {
            Some(result) => result,
            None => {
                drop(lifecycle_guard);
                // Keep any started delivery's accounting running after close,
                // without holding the source lifecycle or dispatch.
                tokio::spawn(async move {
                    if let Err(error) = reply.await {
                        tracing::error!(%recipient, %error, "Moderation reply delivery failed during close");
                    }
                });
                Ok(())
            }
        }
    }

    /// Handle an authority-initiated `TransferAuthority` room operation (v3
    /// only, issue #525).
    ///
    /// The named seated member becomes the room's authority. Every member
    /// receives the usual replay-recorded `AuthorityChanged` broadcast
    /// (personalized `you_are_authority` per recipient); the sender receives
    /// `AuthorityTransferred` and loses every authority capability —
    /// `StartGame`, kick, ban, access, rotation, and further transfers.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(super) async fn handle_transfer_authority_operation(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        target_id: PlayerId,
    ) {
        self.handle_transfer_authority_from_lifecycle(authority_id, operation_id, target_id, None)
            .await;
    }

    /// Validate the acting connection and retain live routes through the authority transfer.
    pub(super) async fn handle_transfer_authority_from_lifecycle(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        target_id: PlayerId,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
        let routed = source_lifecycle.is_some();
        let Some(lifecycle) =
            source_lifecycle.or_else(|| self.connection_manager.client_lifecycle(authority_id))
        else {
            return;
        };
        let Some(close) = self
            .connection_manager
            .close_signal_for_lifecycle(authority_id, &lifecycle)
        else {
            return;
        };
        let Some(authority_lifecycle_guard) =
            close.while_open(Arc::clone(&lifecycle).lock_owned()).await
        else {
            return;
        };
        let server = Arc::clone(self);
        let authority_id = *authority_id;
        let transaction = tokio::spawn(async move {
            server
                .transfer_authority_transaction(
                    &authority_id,
                    operation_id,
                    target_id,
                    lifecycle,
                    authority_lifecycle_guard,
                    close,
                    routed,
                )
                .await;
        });
        if let Err(error) = transaction.await {
            tracing::error!(%authority_id, %error, "Authority transfer transaction failed");
        }
    }

    /// Retain the source through validation, storage, publication and the result.
    async fn transfer_authority_transaction(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        target_id: PlayerId,
        lifecycle: Arc<ClientLifecycle>,
        authority_lifecycle_guard: tokio::sync::OwnedMutexGuard<()>,
        close: ConnectionCloseSignal,
        refresh_activity_on_accept: bool,
    ) {
        if close.requested_reason().is_some()
            || lifecycle.player_id() != *authority_id
            || !self
                .connection_manager
                .lifecycle_matches(authority_id, &lifecycle)
        {
            return;
        }

        let Some(room_id) = self.get_client_room(authority_id).await else {
            self.fail_operation(
                authority_id,
                operation_id,
                "Not currently in a room",
                ErrorCode::NotInRoom,
                &close,
                authority_lifecycle_guard,
            )
            .await;
            return;
        };
        if target_id == *authority_id {
            self.fail_operation(
                authority_id,
                operation_id,
                "The authority cannot transfer to itself",
                ErrorCode::InvalidInput,
                &close,
                authority_lifecycle_guard,
            )
            .await;
            return;
        }

        // Atomic grant under the room mutation gate: a membership change
        // (the target leaving, a joiner arriving) can neither interleave
        // with the fresh validation nor with the role write, so the grant
        // can never land on a departed member.
        let Some((transfer_event_guard, routes)) = close
            .while_open(async {
                let guard = self
                    .message_coordinator
                    .lock_room_event_mutation(&room_id)
                    .await;
                let routes = self.message_coordinator.lease_room_routes(&room_id).await;
                (guard, routes)
            })
            .await
        else {
            return;
        };
        let routes = match routes {
            Ok(routes) => routes,
            Err(error) => {
                drop(transfer_event_guard);
                tracing::error!(%authority_id, %room_id, %error, "Failed to check authority transfer routes");
                self.fail_operation(
                    authority_id,
                    operation_id,
                    "Failed to check room membership",
                    ErrorCode::InternalError,
                    &close,
                    authority_lifecycle_guard,
                )
                .await;
                return;
            }
        };
        let Some(room) = close
            .while_open(self.database.get_room_member_snapshot(&room_id, &target_id))
            .await
        else {
            return;
        };
        let room = match room {
            Ok(Some(room)) => room,
            Ok(None) => {
                drop(routes);
                drop(transfer_event_guard);
                self.fail_operation(
                    authority_id,
                    operation_id,
                    "Room no longer exists",
                    ErrorCode::RoomNotFound,
                    &close,
                    authority_lifecycle_guard,
                )
                .await;
                return;
            }
            Err(error) => {
                drop(routes);
                drop(transfer_event_guard);
                tracing::error!(%authority_id, %room_id, %error, "Authority transfer failed to load room");
                self.fail_operation(
                    authority_id,
                    operation_id,
                    "Failed to load room",
                    ErrorCode::StorageError,
                    &close,
                    authority_lifecycle_guard,
                )
                .await;
                return;
            }
        };
        if room.authority_player != Some(*authority_id) {
            drop(routes);
            drop(transfer_event_guard);
            self.fail_operation(
                authority_id,
                operation_id,
                "Only the room's authority player may transfer the authority role",
                ErrorCode::NotRoomAuthority,
                &close,
                authority_lifecycle_guard,
            )
            .await;
            return;
        }
        if !room.is_member {
            drop(routes);
            drop(transfer_event_guard);
            self.metrics.increment_authority_transfer_conflicts();
            self.fail_operation(
                authority_id,
                operation_id,
                "Transfer target is not a member of this room",
                ErrorCode::TransferTargetNotFound,
                &close,
                authority_lifecycle_guard,
            )
            .await;
            return;
        }
        if let Some(members) = routes.player_ids.as_ref() {
            let rejection = if !members.contains(authority_id) {
                Some(("Not currently routed in the room", ErrorCode::NotInRoom))
            } else if !members.contains(&target_id) {
                self.metrics.increment_authority_transfer_conflicts();
                Some((
                    "Transfer target is not a member of this room",
                    ErrorCode::TransferTargetNotFound,
                ))
            } else {
                None
            };
            if let Some((message, code)) = rejection {
                drop(routes);
                drop(transfer_event_guard);
                self.fail_operation(
                    authority_id,
                    operation_id,
                    message,
                    code,
                    &close,
                    authority_lifecycle_guard,
                )
                .await;
                return;
            }
        }
        // Fresh route read (issue #396 sweep, same class as the kick path's
        // target resolution): a durable row can outlive its membership as
        // residue from a storage-failed detach while the player is routed —
        // or seated — elsewhere. Granting the role onto such a row would
        // announce an authority that can never act for this room, wedge every
        // authority operation behind `NotRoomAuthority`, and later clear the
        // role silently when the residue is repaired — a stale view no event
        // would ever correct.
        if self.get_client_room(&target_id).await != Some(room_id)
            || self
                .connection_manager
                .close_signal_for(&target_id)
                .is_none_or(|close| close.requested_reason().is_some())
        {
            drop(routes);
            drop(transfer_event_guard);
            self.metrics.increment_authority_transfer_conflicts();
            self.fail_operation(
                authority_id,
                operation_id,
                "Transfer target is not a member of this room",
                ErrorCode::TransferTargetNotFound,
                &close,
                authority_lifecycle_guard,
            )
            .await;
            return;
        }
        // The room and route fences are held. Close wins until admission;
        // once admitted, finish the write and publish its ordered event.
        if close.requested_reason().is_some() {
            return;
        }
        self.transfer_authority_owned(
            *authority_id,
            operation_id,
            target_id,
            room_id,
            authority_lifecycle_guard,
            transfer_event_guard,
            routes,
            &close,
            refresh_activity_on_accept,
        )
        .await;
    }

    /// Finish the role write and ordered announcement after caller cancellation.
    #[allow(clippy::too_many_arguments)]
    async fn transfer_authority_owned(
        self: &Arc<Self>,
        authority_id: PlayerId,
        operation_id: RoomOperationId,
        target_id: PlayerId,
        room_id: RoomId,
        authority_lifecycle_guard: tokio::sync::OwnedMutexGuard<()>,
        transfer_event_guard: crate::coordination::RoomEventMutationGuard,
        routes: crate::coordination::RoomRoutesLease,
        source_close: &ConnectionCloseSignal,
        refresh_activity_on_accept: bool,
    ) {
        let authority_id = &authority_id;
        #[cfg(all(test, signal_fish_repository_tests))]
        if let Some((_, pause)) = super::moderation_tests::TRANSFER_COMMIT_PAUSES.remove(&target_id)
        {
            pause.reached.notify_one();
            pause.release.notified().await;
        }
        let result = self
            .database
            .update_room_authority(&room_id, Some(target_id))
            .await;
        drop(routes);
        let granted = match result {
            Ok(granted) => granted,
            Err(error) => {
                drop(transfer_event_guard);
                tracing::error!(%authority_id, %room_id, %error, "Authority transfer failed in storage");
                self.fail_operation(
                    authority_id,
                    operation_id,
                    "Failed to transfer the authority role",
                    ErrorCode::StorageError,
                    source_close,
                    authority_lifecycle_guard,
                )
                .await;
                return;
            }
        };
        if !granted {
            // Unreachable for an authority room (`supports_authority` holds
            // whenever `authority_player` is set); a source-compatible
            // storage adapter reporting otherwise is an infrastructure
            // fault, not a client refusal.
            drop(transfer_event_guard);
            tracing::error!(
                %authority_id,
                %room_id,
                "Authority transfer reported an unsupported authority room"
            );
            self.fail_operation(
                authority_id,
                operation_id,
                "Failed to transfer the authority role",
                ErrorCode::StorageError,
                source_close,
                authority_lifecycle_guard,
            )
            .await;
            return;
        }

        // The authority role write committed, so the routed operation is
        // accepted and refreshes liveness while the source gate is held (#2177).
        if refresh_activity_on_accept {
            self.refresh_client_activity_while_open(authority_id, Some(source_close))
                .await;
        }

        // Sequenced, replay-recorded announcement (same shape as the claim
        // and departure paths): the room mutation guard moves into the FIFO
        // job, so the `AuthorityChanged` can never be overtaken by a
        // membership change that commits after the role write. Delivering it
        // outside this gate let a departure of the freshly granted authority
        // announce the cleared role first, leaving live members with a stale
        // authority view that no event would ever correct (issue #396).
        let notification = Arc::new(ServerMessage::AuthorityChanged {
            authority_player: Some(target_id),
            you_are_authority: false,
        });
        let replay_notification = Arc::clone(&notification);
        let source_change = ServerMessage::AuthorityChanged {
            authority_player: Some(target_id),
            you_are_authority: false,
        };
        let reconnection_manager = self.reconnection_manager.clone();
        let job_server = Arc::clone(self);
        let job_coordinator = Arc::clone(&self.message_coordinator);
        let job_room_id = room_id;
        let job_authority_id = *authority_id;
        let job_source_close = source_close.clone();
        let operation_result = ServerMessage::RoomOperationResult {
            operation_id,
            result: Box::new(RoomOperationResult::AuthorityTransferred {
                player_id: target_id,
            }),
        };
        let completion = self.message_coordinator.enqueue_room_event(
            transfer_event_guard,
            Box::new(move || {
                Box::pin(async move {
                    let _ = job_server
                        .send_moderation_replies(
                            &job_authority_id,
                            &job_source_close,
                            [source_change, operation_result],
                            authority_lifecycle_guard,
                        )
                        .await;
                    let (_drain_tx, drain_rx) = tokio::sync::watch::channel(false);
                    let should_send = || true;
                    let announced = job_coordinator
                        .broadcast_to_room_except_if_with_hook(
                            &job_room_id,
                            &job_authority_id,
                            notification,
                            &should_send,
                            drain_rx,
                            Box::new(move || {
                                Box::pin(async move {
                                    if let Some(reconnection_manager) = reconnection_manager {
                                        reconnection_manager
                                            .record_room_event(
                                                &job_room_id,
                                                replay_notification.as_ref(),
                                            )
                                            .await;
                                    }
                                })
                            }),
                        )
                        .await;
                    match announced {
                        Ok(true) => {
                            tracing::info!(
                                authority = %job_authority_id,
                                player_id = %target_id,
                                room_id = %job_room_id,
                                "Authority transferred the authority role"
                            );
                        }
                        Ok(false) => {
                            tracing::info!(
                                authority = %job_authority_id,
                                player_id = %target_id,
                                room_id = %job_room_id,
                                "Authority transferred the authority role; no live recipient was available for the announcement"
                            );
                        }
                        Err(_) => {
                            tracing::info!(
                                authority = %job_authority_id,
                                player_id = %target_id,
                                room_id = %job_room_id,
                                "Authority transferred the authority role; the announcement failed and is reported by the completion"
                            );
                        }
                    }
                    announced
                })
            }),
        );
        if let Err(error) = completion.await {
            tracing::error!(
                authority = %authority_id,
                %room_id,
                %error,
                "Failed to announce the transferred authority role"
            );
        }

        self.metrics.increment_authority_transfers();
        // Per-session attribution (issue #766): mirrors the server-wide
        // counter into the room's session record.
        if let Some(records) = self.session_records() {
            records.record_authority_transfer(&room_id);
        }
    }

    /// Handle an authority-initiated `RegenerateRoomCode` room operation
    /// (v3 only, issue #525).
    ///
    /// Only the room's designated authority may rotate the code. The fresh
    /// code replaces the stored code and the code registry entry as one
    /// storage action; a candidate that already resolves to another room is
    /// retried with the same bounded budget room creation uses. Each attempt
    /// serializes against same-code joiners through the shared
    /// `room_join:{game}:{code}` distributed lock, so a joiner that resolved
    /// the candidate before the swap joins this room instead of opening a
    /// duplicate. The old code's lock is held across the loop for the same
    /// reason on the outgoing side: a joiner already admitted on the old code
    /// resolves this room, and only post-swap joiners observe the drop.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(super) async fn handle_regenerate_room_code_operation(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
    ) {
        self.handle_regenerate_room_code_from_lifecycle(authority_id, operation_id, None)
            .await;
    }

    pub(super) async fn handle_regenerate_room_code_from_lifecycle(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
        let routed = source_lifecycle.is_some();
        let Some(lifecycle) =
            source_lifecycle.or_else(|| self.connection_manager.client_lifecycle(authority_id))
        else {
            return;
        };
        let server = Arc::clone(self);
        let authority_id = *authority_id;
        let task = tokio::spawn(async move {
            server
                .regenerate_room_code_owned(&authority_id, operation_id, lifecycle, routed)
                .await;
        });
        if let Err(error) = task.await {
            tracing::error!(%authority_id, %error, "Room-code change transaction failed");
        }
    }

    async fn regenerate_room_code_owned(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        operation_id: RoomOperationId,
        lifecycle: Arc<ClientLifecycle>,
        refresh_activity_on_accept: bool,
    ) {
        let Some(close) = self
            .connection_manager
            .close_signal_for_lifecycle(authority_id, &lifecycle)
        else {
            return;
        };
        let Some(authority_lifecycle_guard) =
            close.while_open(Arc::clone(&lifecycle).lock_owned()).await
        else {
            return;
        };
        if lifecycle.player_id() != *authority_id
            || !self
                .connection_manager
                .lifecycle_matches(authority_id, &lifecycle)
        {
            return;
        }

        let Some(room_id) = self.get_client_room(authority_id).await else {
            self.fail_operation(
                authority_id,
                operation_id,
                "Not currently in a room",
                ErrorCode::NotInRoom,
                &close,
                authority_lifecycle_guard,
            )
            .await;
            return;
        };
        let Some(room) = close
            .while_open(self.database.get_room_code_snapshot(&room_id))
            .await
        else {
            return;
        };
        let room = match room {
            Ok(Some(room)) => room,
            Ok(None) => {
                self.fail_operation(
                    authority_id,
                    operation_id,
                    "Room no longer exists",
                    ErrorCode::RoomNotFound,
                    &close,
                    authority_lifecycle_guard,
                )
                .await;
                return;
            }
            Err(error) => {
                tracing::error!(%authority_id, %room_id, %error, "Room-code rotation failed to load room");
                self.fail_operation(
                    authority_id,
                    operation_id,
                    "Failed to load room",
                    ErrorCode::StorageError,
                    &close,
                    authority_lifecycle_guard,
                )
                .await;
                return;
            }
        };
        if room.authority_player != Some(*authority_id) {
            self.fail_operation(
                authority_id,
                operation_id,
                "Only the room's authority player may regenerate the room code",
                ErrorCode::NotRoomAuthority,
                &close,
                authority_lifecycle_guard,
            )
            .await;
            return;
        }

        // Serialize against old-code joiners too (issue #396 sweep): a joiner
        // holding `room_join:{game}:{old}` is mid-admission and must resolve
        // this room before the swap, never observe the dropped code as free
        // and resurrect it as a duplicate. The hold spans the candidate loop;
        // the candidate acquisition below nests under it (lock order
        // old → candidate). Candidate acquisition is non-blocking: two
        // rotations must not wait on each other's old-code locks. Released
        // on every exit from the loop.
        let old_lock_key = format!("room_join:{}:{}", room.game_name, room.code);
        let ttl = self.coordination_lock_ttl(ROOM_JOIN_LOCK_TTL);
        let mut old_lock_renewal = match close
            .while_open(self.distributed_lock.acquire(&old_lock_key, ttl))
            .await
        {
            Some(Ok(handle)) => self.keep_lock_renewed(handle, ttl),
            None => return,
            Some(Err(error)) => {
                tracing::error!(%authority_id, %room_id, %error, "Failed to acquire old room-code lock");
                self.fail_operation(
                    authority_id,
                    operation_id,
                    "Failed to regenerate the room code",
                    ErrorCode::StorageError,
                    &close,
                    authority_lifecycle_guard,
                )
                .await;
                return;
            }
        };

        for _ in 0..REGENERATED_ROOM_CODE_MAX_ATTEMPTS {
            if close.requested_reason().is_some() {
                break;
            }
            let candidate = self.generate_region_room_code();
            if candidate == room.code {
                self.metrics.increment_room_code_collisions();
                continue;
            }
            // Serialize against same-code joiners exactly like room creation:
            // a joiner holding this lock is mid-admission, and a joiner that
            // arrives after the swap resolves the new code to this room. Do
            // not wait here while holding the old-code lock: another rotation
            // can hold this candidate as its old code while seeking ours.
            let lock_key = format!("room_join:{}:{}", room.game_name, candidate);
            let Some(acquired) = close
                .while_open(self.distributed_lock.try_acquire(&lock_key, ttl))
                .await
            else {
                self.release_renewed_lock(&mut old_lock_renewal).await;
                return;
            };
            let lock_handle = match acquired {
                Ok(Some(handle)) => handle,
                Ok(None) => continue,
                Err(error) => {
                    tracing::error!(%authority_id, %room_id, %error, "Failed to acquire candidate room-code lock");
                    self.release_renewed_lock(&mut old_lock_renewal).await;
                    self.fail_operation(
                        authority_id,
                        operation_id,
                        "Failed to regenerate the room code",
                        ErrorCode::StorageError,
                        &close,
                        authority_lifecycle_guard,
                    )
                    .await;
                    return;
                }
            };
            // The hold spans the storage swap; keep the lease renewed so the
            // mutual exclusion cannot silently expire mid-hold (issue #550).
            let mut lock_renewal = self.keep_lock_renewed(lock_handle, ttl);
            // Spectators release the old-code lock after entering the room
            // event lane. Hold that lane across the swap so a spectator that
            // resolved the old code finishes admission before rotation, and
            // one that starts after the swap sees only the new code. Take it
            // after both code locks: a candidate-code join can hold its code
            // lock while waiting for this same lane.
            let gate = self.message_coordinator.lock_room_event_mutation(&room_id);
            // Order the write against socket close after acquiring both code
            // leases and the room gate. Once admitted, finish the storage
            // operation before releasing any of those guards.
            let Some(room_event_guard) = close
                .while_open(gate)
                .await
                .and_then(|guard| close.commit_if_open(|| guard))
            else {
                self.release_renewed_lock(&mut lock_renewal).await;
                self.release_renewed_lock(&mut old_lock_renewal).await;
                return;
            };
            let result = self
                .database
                .update_room_code_snapshot(&room_id, candidate)
                .await;
            drop(room_event_guard);
            match result {
                Ok(room) => {
                    self.release_renewed_lock(&mut lock_renewal).await;
                    self.release_renewed_lock(&mut old_lock_renewal).await;
                    if refresh_activity_on_accept {
                        self.refresh_client_activity_while_open(authority_id, Some(&close))
                            .await;
                    }
                    self.metrics.increment_room_code_regenerations();
                    tracing::info!(
                        authority = %authority_id,
                        room_id = %room_id,
                        room_code = %room.code,
                        "Authority regenerated the room code"
                    );
                    let _ = self
                        .send_room_setting_reply(
                            authority_id,
                            &close,
                            ServerMessage::RoomOperationResult {
                                operation_id,
                                result: Box::new(RoomOperationResult::RoomCodeRegenerated {
                                    room_code: room.code,
                                }),
                            },
                            authority_lifecycle_guard,
                        )
                        .await;
                    return;
                }
                Err(UpdateRoomCodeError::RoomCodeCollision { .. }) => {
                    self.release_renewed_lock(&mut lock_renewal).await;
                    self.metrics.increment_room_code_collisions();
                    continue;
                }
                Err(UpdateRoomCodeError::Storage(error)) => {
                    self.release_renewed_lock(&mut lock_renewal).await;
                    self.release_renewed_lock(&mut old_lock_renewal).await;
                    tracing::error!(%authority_id, %room_id, %error, "Room-code rotation failed in storage");
                    self.fail_operation(
                        authority_id,
                        operation_id,
                        "Failed to regenerate the room code",
                        ErrorCode::StorageError,
                        &close,
                        authority_lifecycle_guard,
                    )
                    .await;
                    return;
                }
            }
        }

        self.release_renewed_lock(&mut old_lock_renewal).await;
        if close.requested_reason().is_some() {
            return;
        }
        tracing::error!(
            %authority_id,
            %room_id,
            attempts = REGENERATED_ROOM_CODE_MAX_ATTEMPTS,
            "Regenerated room-code retry budget exhausted"
        );
        self.fail_operation(
            authority_id,
            operation_id,
            "Could not generate an unused room code",
            ErrorCode::InternalError,
            &close,
            authority_lifecycle_guard,
        )
        .await;
    }

    /// Exclude overlapping evictions without blocking disjoint player pairs.
    async fn lock_moderation_players(
        &self,
        authority: PlayerId,
        target: PlayerId,
    ) -> (super::RoutingWriteGuard, Option<super::RoutingWriteGuard>) {
        let first = authority.min(target);
        let second = authority.max(target);
        let first_guard = self.moderation_player_gates.write(first).await;
        let second_guard = if first == second {
            None
        } else {
            Some(self.moderation_player_gates.write(second).await)
        };
        (first_guard, second_guard)
    }

    /// Shared prologue for the authority-only seat-targeting moderation
    /// operations (`KickPlayer`, `BanPlayer`): fixes the authority's
    /// identity under its lifecycle gate, resolves the room, re-checks
    /// authority on fresh storage state, and validates the target under the
    /// target's lifecycle gate. Refusals return to the caller so it can
    /// release the moderation gate before sending the terminal response.
    /// `Ok(None)` means the connection identity became stale.
    async fn resolve_kick_style_target(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        target_id: &PlayerId,
        lifecycle: &Arc<ClientLifecycle>,
    ) -> ModerationResolution {
        // Fix the authority's connection identity and membership with its
        // lifecycle gate (same prologue as every room operation handler).
        // The guard is carried out through [`ModerationTarget`] so the
        // eviction it authorizes cannot interleave with the authority's own
        // disconnect/leave processing.
        let authority_lifecycle_guard = Arc::clone(lifecycle).lock_owned().await;
        #[cfg(test)]
        self.pause_after_moderation_authority_lock_for_test().await;
        if lifecycle.player_id() != *authority_id
            || !self
                .connection_manager
                .lifecycle_matches(authority_id, lifecycle)
        {
            return Ok(None);
        }

        let Some(room_id) = self.get_client_room(authority_id).await else {
            return Err(("Not currently in a room", ErrorCode::NotInRoom));
        };
        let room = match self.database.get_room_start_snapshot(&room_id).await {
            Ok(Some(room)) => room,
            Ok(None) => {
                return Err(("Room no longer exists", ErrorCode::RoomNotFound));
            }
            Err(error) => {
                tracing::error!(%authority_id, %room_id, %error, "Moderation failed to load room");
                return Err(("Failed to load room", ErrorCode::StorageError));
            }
        };
        if room.authority_player != Some(*authority_id) {
            return Err((
                "Only the room's authority player may moderate this room",
                ErrorCode::NotRoomAuthority,
            ));
        }
        if target_id == authority_id {
            return Err((
                "The authority cannot target itself; use LeaveRoom instead",
                ErrorCode::InvalidInput,
            ));
        }

        // Hold the target's lifecycle gate across validation and removal:
        // the `leave_room_locked` contract requires the caller to hold the
        // departing connection's lifecycle gate, and holding it here
        // serializes against a concurrent disconnect (which snapshots
        // membership and arms reconnection under the same gate) so neither
        // path can act on a stale seat. Revalidate after waiting: an old
        // socket can finish unregistering while this kick waits, and its
        // guard cannot protect a new socket that reconnects as this player.
        let target_lifecycle = self.connection_manager.client_lifecycle(target_id);
        let target_lifecycle_guard = match target_lifecycle {
            Some(target) => {
                let guard = Arc::clone(&target).lock_owned().await;
                if target.player_id() == *target_id
                    && self
                        .connection_manager
                        .lifecycle_matches(target_id, &target)
                {
                    Some(guard)
                } else {
                    None
                }
            }
            None => None,
        };

        // Fresh storage truth under the gate: the target may have left (or a
        // previous kick landed) between the routing check and now, and the
        // authority may have changed hands. Re-validate both rather than
        // trusting the pre-gate snapshot.
        let room = match self
            .database
            .get_room_player_snapshot(&room_id, target_id)
            .await
        {
            Ok(Some(room)) => room,
            Ok(None) => {
                return Err(("Room no longer exists", ErrorCode::RoomNotFound));
            }
            Err(error) => {
                tracing::error!(%authority_id, %room_id, %error, "Moderation failed to re-load room");
                return Err(("Failed to load room", ErrorCode::StorageError));
            }
        };
        if room.authority_player != Some(*authority_id) {
            return Err((
                "Only the room's authority player may moderate this room",
                ErrorCode::NotRoomAuthority,
            ));
        }
        // A disconnect with reconnection enabled removes the durable member
        // and arms a pending record; from the room's perspective that seat is
        // still held until the window closes. Evicting such a seat removes
        // no absent row: a kick tombstones the record, while a ban keeps it
        // claimable and refuses it through the room ban list.
        let target_seated_in_row = room.player.is_some();
        if !target_seated_in_row {
            let pending_record_room = match &self.reconnection_manager {
                Some(manager) => manager.pending_reconnection_room(target_id).await,
                None => None,
            };
            if pending_record_room != Some(room_id) {
                return Err((
                    "Moderation target is not a member of this room",
                    ErrorCode::KickTargetNotFound,
                ));
            }
        }

        Ok(Some(ModerationTarget {
            room_id,
            target_seated_in_row,
            target_lifecycle_guard,
            authority_lifecycle_guard,
        }))
    }

    /// Shared eviction core for `KickPlayer` and `BanPlayer` (issue #525).
    ///
    /// Callers have validated authority and target membership via
    /// [`Self::resolve_kick_style_target`] and still hold the authority
    /// lifecycle guard and any live target guard. A kick tombstones this
    /// room's pending record before durable removal; a ban keeps the record
    /// claimable because its ban list already refuses reconnection until an
    /// unban. A target still routed in this room receives a best-effort
    /// farewell and the `4007 kicked` close, and the seat is removed through
    /// the ordinary departure machinery. A target whose live route is in
    /// another room — a seated route or a spectator session — means this
    /// room's row is stale residue or a pending/tombstoned record: its live
    /// membership, the reconnection credential for its actual room, its
    /// farewell, and its connection are untouched (issue #396).
    async fn evict_member_by_authority(
        self: &Arc<Self>,
        authority_id: &PlayerId,
        target_id: &PlayerId,
        room_id: RoomId,
        target_seated_in_row: bool,
        eviction: PlayerEviction,
        room_event_guard: RoomEventMutationGuard,
    ) {
        // The target's live route decides what this eviction removes: a
        // route in THIS room is the seat being evicted, while a route in any
        // other room means this room's row is stale residue (a
        // storage-failed detach that outlived its departure). Removing the
        // residue must not disturb the target's live membership elsewhere —
        // its farewell, credential, and close all belong to the room it is
        // actually in (issue #396).

        // A kick tombstones the pending record under this same room gate, so
        // reconnect either restored before admission (and we hold the new
        // target lifecycle) or sees the tombstone before restoring. A ban
        // keeps the record claimable: its durable ban write and this eviction
        // share the room gate, and the reconnect restore refuses a banned
        // record with BANNED while a mid-window unban still honors the token.
        if matches!(eviction, PlayerEviction::Kick) {
            if let Some(manager) = &self.reconnection_manager {
                if manager.pending_reconnection_room(target_id).await == Some(room_id) {
                    manager.mark_reconnection_kicked(target_id).await;
                }
            }
        }

        // Fresh route read under the room gate: a reconnection
        // claim that completed against the tombstone re-keyed its live
        // connection to the restored seat, and the branch below must observe
        // that route rather than a pre-gate snapshot (issue #396). This
        // stays correct only while the claim's restore AND its connection
        // re-key happen inside one room-mutation-gate hold
        // (`ReconnectionManager`'s restore transaction spans the gate
        // acquire through the reassignment, `src/server/reconnection_service.rs`);
        // moving the re-key outside that hold would let a kick lose to a
        // mid-flight claim.
        // A live spectator session in another room is a live membership
        // elsewhere too (issue #396): the seated-route read cannot see it,
        // so it is queried separately.
        let routed_room = self.get_client_room(target_id).await;
        let spectator_room = self.spectator_service.spectator_room(target_id);
        #[cfg(test)]
        self.pause_after_moderation_route_for_test().await;
        let evicts_live_membership_elsewhere = matches!(routed_room, Some(routed) if routed != room_id)
            || matches!(spectator_room, Some(live) if live != room_id);

        // The pre-issued token is keyed by player id alone and binds to the
        // room the target currently occupies, so removing it here would
        // destroy the credential of a live membership elsewhere. Only the
        // eviction of a seat in THIS room discards it.
        if !evicts_live_membership_elsewhere {
            self.discard_pre_issued_reconnection_token(target_id).await;
        }

        // Best-effort farewell: the non-blocking send parks neither this
        // handler (which holds both lifecycle gates) nor the target's writer,
        // and a full queue must neither delay the removal nor reclassify the
        // close. The close frame (`4007 kicked`) remains the attribution
        // signal that always survives. A target whose live membership is in
        // another room — a seated route or a spectator session — is not
        // being removed from anything it can observe, so it receives neither
        // the farewell nor the close (issue #396).
        if !evicts_live_membership_elsewhere {
            let _ = self
                .message_coordinator
                .try_send_to_player(
                    target_id,
                    Arc::new(ServerMessage::Error {
                        message: "You were removed from the room by its authority player."
                            .to_string(),
                        error_code: Some(ErrorCode::Kicked),
                    }),
                )
                .await;
        }

        tracing::info!(
            authority = %authority_id,
            player_id = %target_id,
            room_id = %room_id,
            "Authority removed a player from the room"
        );

        if routed_room == Some(room_id) {
            // Routed seat: the ordinary departure machinery owns the durable
            // removal, terminal watermark, sequenced replay-recorded
            // `PlayerLeft` broadcast, and departure re-planning.
            self.leave_room_with_gate(target_id, room_id, room_event_guard)
                .await;
        } else if target_seated_in_row {
            // Stale durable row: the seat is present in storage without a
            // route in this room (a storage-failed detach, or the target
            // already joined another room before the repair ran). Remove the
            // residue without touching the target's live membership
            // elsewhere: no live route and no terminal watermark exist here,
            // so the honest `PlayerLeft` is suppressed and peers reconcile
            // the roster from their next baseline (the same degradation
            // class as the leave path's no-watermark branch).
            // The removal and any kick tombstone above are serialized against
            // an in-flight claim through the room mutation gate: a claim that
            // restores after this gate re-reads the room, finds no seat, and
            // observes the kick tombstone or the room ban list.
            match self
                .database
                .remove_player_from_room(&room_id, target_id)
                .await
            {
                Ok(_) => {
                    self.pending_durable_player_detaches
                        .remove(&(room_id, *target_id));
                }
                Err(error) => {
                    // Keep the seat in the durable-detach backlog like the
                    // leave path's storage-error branch; the kick tombstone
                    // or room ban list still blocks every claim.
                    tracing::error!(
                        %target_id,
                        %room_id,
                        %error,
                        "Durable removal failed during authority eviction; queueing durable-detach repair"
                    );
                    self.pending_durable_player_detaches
                        .insert((room_id, *target_id), None);
                }
            }
            drop(room_event_guard);

            // Mirror the routed path's post-departure re-planning: a removed
            // member may have hosted the room's active non-relay session.
            self.handle_session_member_departure(&room_id, target_id)
                .await;
        } else {
            drop(room_event_guard);
        }
        // The kick must win before a queued unregister can acquire this gate.
        let kicked_close = self.connection_manager.close_signal_for(target_id);
        if !evicts_live_membership_elsewhere {
            if let Some(close) = kicked_close {
                close.request_close(CloseReason::Kicked);
            }
        }
    }

    /// Take the target lifecycle before the room gate. If the target had no
    /// socket, check again under the room gate to catch a completed reconnect.
    async fn lock_moderation_eviction(
        &self,
        room_id: &RoomId,
        target_id: &PlayerId,
        mut target_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> (
        RoomEventMutationGuard,
        Option<tokio::sync::OwnedMutexGuard<()>>,
    ) {
        loop {
            if target_guard.is_none() {
                if let Some(lifecycle) = self.connection_manager.client_lifecycle(target_id) {
                    let guard = Arc::clone(&lifecycle).lock_owned().await;
                    if lifecycle.player_id() != *target_id
                        || !self
                            .connection_manager
                            .lifecycle_matches(target_id, &lifecycle)
                    {
                        continue;
                    }
                    target_guard = Some(guard);
                }
            }

            let room_guard = self
                .message_coordinator
                .lock_room_event_mutation(room_id)
                .await;
            if target_guard.is_some()
                || self
                    .connection_manager
                    .client_lifecycle(target_id)
                    .is_none()
            {
                return (room_guard, target_guard);
            }
        }
    }

    /// Check the current role while callers retain their room mutation guard.
    /// Callers release that guard before delivering any refusal.
    async fn check_room_authority(
        &self,
        authority_id: &PlayerId,
        room_id: &RoomId,
    ) -> Result<(), (&'static str, ErrorCode)> {
        let room = match self.database.get_room_start_snapshot(room_id).await {
            Ok(Some(room)) => room,
            Ok(None) => return Err(("Room no longer exists", ErrorCode::RoomNotFound)),
            Err(error) => {
                tracing::error!(%authority_id, %room_id, %error, "Room setting failed to load room");
                return Err(("Failed to load room", ErrorCode::StorageError));
            }
        };
        if room.authority_player != Some(*authority_id) {
            return Err((
                "Only the room's authority player may moderate this room",
                ErrorCode::NotRoomAuthority,
            ));
        }
        Ok(())
    }

    /// Send the correlated terminal failure for a moderation operation.
    ///
    /// The failure envelope charges the sender's per-connection error-reply
    /// budget (issue #518): refused-operation spam is the same
    /// one-write-one-reply amplification channel as malformed-frame
    /// refusals. An exhausted budget withholds the envelope and closes the
    /// connection with `4006 inbound_rate_limited` instead.
    async fn fail_operation(
        &self,
        player_id: &PlayerId,
        operation_id: RoomOperationId,
        reason: impl Into<String>,
        error_code: ErrorCode,
        close: &ConnectionCloseSignal,
        lifecycle_guard: tokio::sync::OwnedMutexGuard<()>,
    ) {
        if close
            .while_open(self.connection_manager.charge_error_reply(player_id))
            .await
            != Some(true)
        {
            return;
        }
        let message = ServerMessage::room_operation_failed(operation_id, reason, Some(error_code));
        let _ = self
            .send_room_setting_reply(player_id, close, message, lifecycle_guard)
            .await;
    }
}
