use crate::coordination::ConnectionCloseSignal;
use crate::protocol::compact::{
    compact_header_has_codec, decode_compact_client_frame, CompactClientFrame, CompactCodecSection,
    CompactDelivery,
};
use crate::protocol::raw_relay::compact_json_payload;
use crate::protocol::{
    ClientMessage, DeliveryClass, ErrorCode, GameDataEncoding, PlayerId, RoomId, ServerMessage,
};
use bytes::Bytes;
use std::future::Future;
use std::sync::Arc;
#[cfg(all(test, signal_fish_repository_tests))]
use std::sync::LazyLock;

use super::roster_retry::RosterRetry;
use super::signaling::canonical_json_len;
use super::{ClientLifecycle, EnhancedGameServer};
/// Pause a relay at a budget wait (#686), before the close/stamp fence (#826),
/// or after a successful addressed target resolution (#2049).
#[cfg(all(test, signal_fish_repository_tests))]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum RelayAdmissionStage {
    BeforeSenderBudget,
    BeforeRoomBudget,
    StampBoundary,
    AddressedTargetResolved,
}

#[cfg(all(test, signal_fish_repository_tests))]
pub(super) struct RelayAdmissionPause {
    pub(super) reached: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
}

#[cfg(all(test, signal_fish_repository_tests))]
pub(super) fn arm_relay_admission_pause(
    player_id: PlayerId,
    stage: RelayAdmissionStage,
) -> Arc<RelayAdmissionPause> {
    let pause = Arc::new(RelayAdmissionPause {
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    RELAY_ADMISSION_PAUSES.insert((player_id, stage), Arc::clone(&pause));
    pause
}

#[cfg(all(test, signal_fish_repository_tests))]
async fn pause_relay_admission(player_id: &PlayerId, stage: RelayAdmissionStage) {
    if let Some((_, pause)) = RELAY_ADMISSION_PAUSES.remove(&(*player_id, stage)) {
        pause.reached.notify_one();
        pause.release.notified().await;
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
static RELAY_ADMISSION_PAUSES: LazyLock<
    dashmap::DashMap<(PlayerId, RelayAdmissionStage), Arc<RelayAdmissionPause>>,
> = LazyLock::new(dashmap::DashMap::new);

impl EnhancedGameServer {
    fn relay_source_is_current(
        &self,
        player_id: &PlayerId,
        source_lifecycle: Option<&Arc<ClientLifecycle>>,
    ) -> bool {
        source_lifecycle
            .is_none_or(|source| self.connection_manager.lifecycle_matches(player_id, source))
    }

    /// Store self-declared peer metadata and refresh a running Direct host plan.
    ///
    /// Call this method through an `Arc<EnhancedGameServer>`. Its owned
    /// transaction continues if the calling task is canceled.
    pub async fn handle_provide_connection_info(
        self: &Arc<Self>,
        player_id: &PlayerId,
        connection_info: crate::protocol::ConnectionInfo,
    ) {
        self.handle_provide_connection_info_from_lifecycle(player_id, connection_info, None)
            .await;
    }

    pub(super) async fn handle_provide_connection_info_from_lifecycle(
        self: &Arc<Self>,
        player_id: &PlayerId,
        connection_info: crate::protocol::ConnectionInfo,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
        let routed = source_lifecycle.is_some();
        let Some(lifecycle) =
            source_lifecycle.or_else(|| self.connection_manager.client_lifecycle(player_id))
        else {
            return;
        };
        let Some(source_close) = self
            .connection_manager
            .close_signal_for_lifecycle(player_id, &lifecycle)
        else {
            return;
        };
        let server = Arc::clone(self);
        let player_id = *player_id;
        let task = tokio::spawn(async move {
            server
                .provide_connection_info_owned(
                    &player_id,
                    connection_info,
                    lifecycle,
                    source_close,
                    routed,
                )
                .await;
        });
        if let Err(error) = task.await {
            tracing::error!(%player_id, %error, "Peer metadata transaction failed");
        }
    }

    /// Store metadata for a live member or publish its Direct host endpoint change.
    async fn provide_connection_info_owned(
        &self,
        player_id: &PlayerId,
        mut connection_info: crate::protocol::ConnectionInfo,
        lifecycle: Arc<ClientLifecycle>,
        source_close: ConnectionCloseSignal,
        refresh_activity_on_accept: bool,
    ) {
        let Some(_lifecycle_guard) = source_close.while_open(lifecycle.lock()).await else {
            return;
        };
        if lifecycle.player_id() != *player_id
            || !self
                .connection_manager
                .lifecycle_matches(player_id, &lifecycle)
            || source_close.requested_reason().is_some()
        {
            return;
        }

        // Per-entry size cap, checked before any storage or fan-out
        // (issue #524). The entry is stored verbatim and broadcast to every
        // room member in `GameStarting.peer_connections` and room snapshots,
        // so an unbounded entry shared across a full roster can push those
        // aggregate payloads past `max_outbound_message_size` and close every
        // recipient with `OutboundMessageTooLarge` — a one-shot peer-eviction
        // primitive. The measure is the same canonical JSON bytes that are
        // broadcast, mirroring the `Signal` payload cap.
        let info_bytes = canonical_json_len(&connection_info);
        if info_bytes > self.config.max_connection_info_bytes {
            self.send_error_to_player_on_socket(
                player_id,
                &source_close,
                format!(
                    "Connection info is {} bytes; the maximum allowed is {} bytes",
                    info_bytes, self.config.max_connection_info_bytes
                ),
                ErrorCode::MessageTooLarge,
            )
            .await;
            return;
        }

        let Some(room_id) = self.get_client_room(player_id).await else {
            self.send_error_to_player_on_socket(
                player_id,
                &source_close,
                "Not in a room".to_string(),
                ErrorCode::NotInRoom,
            )
            .await;
            return;
        };

        let mut retry = RosterRetry::new();
        let (room_event_guard, route) = loop {
            // Admission only reads state. A closing source can release its
            // lifecycle here, before a write or Direct plan publication starts.
            let Some((room_event_guard, route)) = source_close
                .while_open(async {
                    let guard = self
                        .message_coordinator
                        .lock_room_event_mutation(&room_id)
                        .await;
                    let route = self
                        .message_coordinator
                        .lease_room_member_route(&room_id, player_id)
                        .await;
                    (guard, route)
                })
                .await
            else {
                return;
            };
            if source_close.requested_reason().is_some() {
                return;
            }
            let route = match route {
                Ok(route) => route,
                Err(error) => {
                    drop(room_event_guard);
                    tracing::warn!(%player_id, %room_id, %error, "Failed to check peer metadata route");
                    self.send_error_to_player_on_socket(
                        player_id,
                        &source_close,
                        "Failed to check room membership".into(),
                        ErrorCode::InternalError,
                    )
                    .await;
                    return;
                }
            };
            if route.is_routed == Some(false) {
                drop(route);
                drop(room_event_guard);
                self.send_error_to_player_on_socket(
                    player_id,
                    &source_close,
                    "Not currently routed in the room".into(),
                    ErrorCode::NotInRoom,
                )
                .await;
                return;
            }
            let stored = self.active_session_plan(&room_id).filter(|plan| {
                plan.topology == crate::protocol::Topology::Host
                    && plan.transport == crate::protocol::Transport::Direct
                    && plan.host == Some(*player_id)
            });
            if let Some(stored) = stored {
                drop(route);
                let result = self
                    .prepare_direct_endpoint_refresh(
                        &room_id,
                        player_id,
                        connection_info,
                        stored,
                        room_event_guard,
                        &source_close,
                    )
                    .await;
                let updated = match result {
                    Ok(updated) => updated,
                    // Read the plan and the roster again.
                    Err(unsent) if retry.wait(&source_close).await => {
                        connection_info = unsent;
                        continue;
                    }
                    Err(_) => false,
                };
                if updated {
                    if refresh_activity_on_accept {
                        self.refresh_client_activity_while_open(player_id, Some(&source_close))
                            .await;
                    }
                } else {
                    self.send_error_to_player_on_socket(
                        player_id,
                        &source_close,
                        "Failed to update Direct host endpoint; retry the connection info"
                            .to_string(),
                        ErrorCode::InternalError,
                    )
                    .await;
                }
                return;
            }
            break (room_event_guard, route);
        };

        tracing::info!(%player_id, %room_id, "Player provided legacy peer connection metadata");

        let result = self
            .database
            .update_player_connection_info(&room_id, player_id, connection_info)
            .await;
        drop(route);
        drop(room_event_guard);
        match result {
            // Confirmed write: the caller asked for no receipt, so silence is
            // the success contract.
            Ok(true) => {
                if refresh_activity_on_accept {
                    self.refresh_client_activity_while_open(player_id, Some(&source_close))
                        .await;
                }
                return;
            }
            // A vanished membership row (`Ok(false)`; teardown raced us) and
            // a storage failure both mean peers will never see this metadata
            // at `GameStarting`. Treating either as success used to make the
            // loss indistinguishable from stored (#396 sweep): both fall
            // through to one honest client reply.
            Ok(false) => tracing::warn!(
                %player_id,
                %room_id,
                "Legacy peer metadata write landed on a vanished membership row"
            ),
            Err(e) => tracing::error!(
                %player_id,
                %room_id,
                "Failed to store legacy peer metadata: {}",
                e
            ),
        }

        self.send_error_to_player_on_socket(
            player_id,
            &source_close,
            "Failed to store legacy peer metadata".to_string(),
            ErrorCode::InternalError,
        )
        .await;
    }

    /// Charge one game-data frame's sender-controlled payload size against
    /// the sender's per-window byte budget (`rate_limit.max_relay_bytes`,
    /// issue #519, or the sender's per-app override, issue #530) and the
    /// relaying room's aggregate per-window ceiling
    /// (`rate_limit.max_room_relay_bytes`, issue #530).
    ///
    /// Called only for a sender that is routed in a room (a roomless frame is
    /// never relayed and must keep its pinned `NOT_IN_ROOM` reply), before
    /// the fan-out is built. The sender budget is charged first so a frame
    /// its own sender cannot afford never drains its room's ceiling; a room
    /// rejection leaves the frame unrelayed with a wire error. The accepted
    /// charge is recorded for egress accounting — server-wide and, for
    /// allowlisted applications, per-app — only after both budgets admitted
    /// the frame.
    ///
    /// The caller holds the source lifecycle gate across this call (issue
    /// #686), so a rejection is returned instead of replied to: the refusal
    /// reply locks the same gate and must be sent after the caller releases
    /// it.
    async fn check_and_charge_relay_bytes(
        &self,
        player_id: &PlayerId,
        room_id: &crate::protocol::RoomId,
        encoding: crate::protocol::GameDataEncoding,
        bytes: u64,
    ) -> Result<(), crate::rate_limit::RateLimitError> {
        // Resolved once per frame; reads are lock-guarded and project only
        // Copy fields, so the relay hot path stays allocation-free.
        let app_policy = self.client_app_relay_policy(player_id);
        // Both budget waits suspend the admission; regressions pin the
        // source gate across each one (issue #686).
        #[cfg(all(test, signal_fish_repository_tests))]
        pause_relay_admission(player_id, RelayAdmissionStage::BeforeSenderBudget).await;
        self.rate_limiter
            .check_relay_bytes(player_id, bytes, app_policy)
            .await?;
        #[cfg(all(test, signal_fish_repository_tests))]
        pause_relay_admission(player_id, RelayAdmissionStage::BeforeRoomBudget).await;
        self.rate_limiter
            .check_room_relay_bytes(room_id, bytes)
            .await?;
        self.metrics.record_relay_bytes(bytes);
        if let Some(policy) = app_policy {
            self.metrics.record_app_relay_bytes(&policy.app_id, bytes);
        }
        // Per-session traffic attribution (issue #766): sender-side accepted
        // frames, bytes, and the frame's wire encoding. A DashMap shard write
        // guard (short sync critical section, no await) under the
        // already-charged admission; unknown rooms (closed between admission
        // and attribution) attribute nothing.
        if let Some(records) = self.session_records() {
            records.record_game_data(room_id, bytes, encoding.as_wire_str());
        }
        Ok(())
    }

    /// Handle JSON game data fan-out with coordination.
    pub async fn handle_game_data(
        &self,
        player_id: &PlayerId,
        data: serde_json::Value,
        class: Option<DeliveryClass>,
        key: Option<u32>,
    ) {
        self.handle_game_data_from_lifecycle(
            player_id,
            TextGameDataPayload::Value(data),
            class,
            key,
            None,
        )
        .await;
    }

    /// Count payload bytes once before the coordinated JSON relay handoff.
    pub(crate) async fn handle_game_data_from_lifecycle(
        &self,
        player_id: &PlayerId,
        data: TextGameDataPayload,
        class: Option<DeliveryClass>,
        key: Option<u32>,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
        let source_lifecycle =
            source_lifecycle.or_else(|| self.connection_manager.client_lifecycle(player_id));
        let source_close = source_lifecycle.as_ref().and_then(|lifecycle| {
            self.connection_manager
                .close_signal_for_lifecycle(player_id, lifecycle)
        });
        if source_lifecycle.is_some() && source_close.is_none() {
            return;
        }
        let valid = if self.client_supports_v3(player_id) {
            matches!(
                (class, key),
                (
                    None | Some(DeliveryClass::Reliable | DeliveryClass::Volatile),
                    None
                ) | (Some(DeliveryClass::Latest), Some(_))
            )
        } else {
            class.is_none() && key.is_none()
        };
        if !valid {
            let _ = self
                .send_error_to_player_for_source(
                    player_id,
                    "Invalid delivery class: latest requires a key; reliable and volatile forbid one"
                        .to_string(),
                    Some(ErrorCode::InvalidDeliveryClass),
                    source_lifecycle.as_ref(),
                )
                .await;
            return;
        }

        // Text-lane ceiling (#634, #2170): the configured
        // `security.max_game_data_bytes.json` cap, else `security.max_message_size`,
        // bounds the sender-controlled payload bytes (the same `charged_len`
        // measure the relay budgets charge: the length as sent on the fast path,
        // the canonical JSON length on the typed path) before anything is charged
        // or fanned out. Ordinary text WebSocket frames already pass the
        // receive-loop `max_message_size` check; compact `enc=json` frames and
        // internal text relays meet this effective cap here. Rejected frames
        // charge no budget and refresh no liveness (#2176); accepted and roomless
        // frames refresh below under the source gate. The measure is memoized:
        // computed only when a consumer needs it (the cap or the relay-byte
        // charge), at most once per frame.
        let mut payload_bytes_cache: Option<usize> = None;
        let mut payload_bytes = || *payload_bytes_cache.get_or_insert_with(|| data.charged_len());
        let configured_cap = self
            .config
            .max_game_data_bytes
            .as_ref()
            .and_then(|limits| limits.cap_for(GameDataEncoding::Json));
        let cap = configured_cap.unwrap_or(self.config.max_message_size);
        if payload_bytes() > cap {
            let message = match configured_cap {
                Some(_) => format!(
                    "JSON game data is {} bytes; the maximum allowed for \
                     the json encoding is {cap} bytes",
                    payload_bytes()
                ),
                None => format!(
                    "JSON game data is {} bytes; the maximum allowed is {cap} bytes",
                    payload_bytes()
                ),
            };
            let _ = self
                .send_error_to_player_for_source(
                    player_id,
                    message,
                    Some(ErrorCode::MessageTooLarge),
                    source_lifecycle.as_ref(),
                )
                .await;
            return;
        }

        // Hold the source gate from room lookup through stamp/enqueue:
        // a queued leave can change membership without replacing the lifecycle.
        let Some(source_gate) = while_relay_open(
            source_close.as_ref(),
            lock_relay_lifecycle(source_lifecycle.as_ref()),
        )
        .await
        else {
            return;
        };
        if !self.relay_source_is_current(player_id, source_lifecycle.as_ref()) {
            return;
        }
        if let Some(room_id) = self.get_client_room(player_id).await {
            // The sender-controlled JSON payload is the budget measure
            // (memoized above, shared with the per-encoding cap).
            let Some(admission) = while_relay_open(
                source_close.as_ref(),
                self.check_and_charge_relay_bytes(
                    player_id,
                    &room_id,
                    crate::protocol::GameDataEncoding::Json,
                    payload_bytes() as u64,
                ),
            )
            .await
            else {
                return;
            };
            if let Err(e) = admission {
                // The refusal reply locks the source gate itself; it is sent
                // only after this frame's admission released it.
                drop(source_gate);
                let _ = self
                    .send_error_to_player_for_source(
                        player_id,
                        e.to_string(),
                        Some(ErrorCode::RateLimitExceeded),
                        source_lifecycle.as_ref(),
                    )
                    .await;
                return;
            }
            // Only validated and budget-admitted text frames refresh liveness.
            // Rejected frames must not keep an idle client or room alive (#2176).
            if while_relay_open(
                source_close.as_ref(),
                self.refresh_client_activity(player_id),
            )
            .await
            .is_none()
            {
                return;
            }
            let connection_manager = &self.connection_manager;
            let expected_room = room_id;
            let expected_epoch = connection_manager
                .current_relay_stamp_in_room(player_id, &room_id)
                .map(|stamp| stamp.epoch);
            let source_ref = &source_lifecycle;
            let mut build_message = one_shot_message_builder(move || {
                let stamp = connection_manager.next_relay_stamp_at_epoch(
                    player_id,
                    &expected_room,
                    expected_epoch,
                    source_ref.as_ref(),
                )?;
                Some(data.into_message(*player_id, stamp, class, key))
            });
            #[cfg(all(test, signal_fish_repository_tests))]
            pause_relay_admission(player_id, RelayAdmissionStage::StampBoundary).await;
            self.broadcast_game_data_with(
                player_id,
                &room_id,
                source_gate,
                source_lifecycle.as_ref(),
                source_close.as_ref(),
                &mut build_message,
            )
            .await;
        } else {
            // Roomless frames keep their pre-existing liveness contract: the
            // validated frame refreshes activity before the NOT_IN_ROOM reply.
            if while_relay_open(
                source_close.as_ref(),
                self.refresh_client_activity(player_id),
            )
            .await
            .is_none()
            {
                return;
            }
            // Refusal delivery acquires the same source gate.
            drop(source_gate);
            // Every sibling surface (ProvideConnectionInfo, Signal,
            // Authority) rejects unseated senders with NOT_IN_ROOM; leaving
            // these lanes silent made "relayed" indistinguishable from
            // "dropped" during teardown races (#396 sweep).
            let _ = self
                .send_error_to_player_for_source(
                    player_id,
                    "Not in a room".to_string(),
                    Some(ErrorCode::NotInRoom),
                    source_lifecycle.as_ref(),
                )
                .await;
        }
    }

    /// Handle binary game data payloads with coordination.
    /// Uses Bytes for zero-copy cloning during broadcast.
    pub async fn handle_game_data_binary(
        &self,
        player_id: &PlayerId,
        encoding: GameDataEncoding,
        payload: Bytes,
    ) {
        self.handle_game_data_binary_with_lifecycle(
            player_id,
            encoding,
            payload,
            None,
            None,
            CompactDelivery::Reliable,
            None,
        )
        .await;
    }

    pub(crate) async fn handle_game_data_binary_from_lifecycle(
        &self,
        player_id: &PlayerId,
        encoding: GameDataEncoding,
        payload: Bytes,
        source_lifecycle: Arc<ClientLifecycle>,
    ) {
        self.handle_game_data_binary_with_lifecycle(
            player_id,
            encoding,
            payload,
            Some(source_lifecycle),
            None,
            CompactDelivery::Reliable,
            None,
        )
        .await;
    }

    /// Relay one compact game-data frame (#2049) from a connection that
    /// negotiated `compact_game_data`. The token-binding tag, if any, is
    /// already verified and removed.
    ///
    /// The header's `enc` must be the negotiated format. An `enc=json`
    /// payload takes the text lane as raw JSON, after the relay payload
    /// check (no repeated object key). Every other payload takes the binary
    /// lane with its class. An addressed frame names its target by sender
    /// index. A malformed or invalid frame is refused with `INVALID_INPUT`;
    /// an oversized payload is refused with `MESSAGE_TOO_LARGE`. The socket
    /// stays open.
    ///
    /// A frame with a codec section (#2057) takes the binary lane with its
    /// section, also for `enc=json`: the body is not JSON. The server reads
    /// only the codec byte and the reset basis. A connection without the
    /// `game_data_codecs` capability gets the refusal of the base protocol.
    /// Every refused codec frame ends the sender's codec stream.
    pub(crate) async fn handle_compact_game_data_frame_from_lifecycle(
        self: &Arc<Self>,
        player_id: &PlayerId,
        frame: Bytes,
        source_lifecycle: Arc<ClientLifecycle>,
    ) {
        let has_codec = compact_header_has_codec(&frame);
        let refusal = if has_codec
            && self
                .connection_manager
                .game_data_codecs(player_id)
                .is_empty()
        {
            Some(COMPACT_RESERVED_BIT_REFUSAL.to_string())
        } else {
            self.relay_compact_game_data_frame(player_id, &frame, &source_lifecycle)
                .await
        };
        if let Some(message) = refusal {
            if has_codec {
                self.connection_manager
                    .end_codec_stream(player_id, Some(&source_lifecycle));
            }
            tracing::debug!(%player_id, %message, "Refused compact game data frame");
            let _ = self
                .send_error_to_player_from_lifecycle(
                    player_id,
                    message,
                    Some(ErrorCode::InvalidInput),
                    source_lifecycle,
                )
                .await;
        }
    }

    /// Decode and relay one compact frame. The result is the text of an
    /// `INVALID_INPUT` refusal, if any.
    async fn relay_compact_game_data_frame(
        self: &Arc<Self>,
        player_id: &PlayerId,
        frame: &Bytes,
        source_lifecycle: &Arc<ClientLifecycle>,
    ) -> Option<String> {
        let format = self.client_game_data_format(player_id);
        match decode_compact_client_frame(frame) {
            Err(error) => Some(format!("Invalid compact game data frame: {error}")),
            Ok(decoded) if decoded.encoding() != format => Some(format!(
                "Compact frame encoding {} does not match the negotiated game data format {}",
                decoded.encoding().as_wire_str(),
                format.as_wire_str()
            )),
            Ok(CompactClientFrame::Broadcast {
                encoding,
                delivery,
                codec: Some(codec),
                payload,
            }) => {
                let payload = frame_payload(frame, payload);
                self.handle_game_data_binary_with_lifecycle(
                    player_id,
                    encoding,
                    payload,
                    Some(Arc::clone(source_lifecycle)),
                    None,
                    delivery,
                    Some(codec),
                )
                .await;
                None
            }
            Ok(CompactClientFrame::Broadcast {
                encoding: GameDataEncoding::Json,
                delivery,
                codec: None,
                payload,
            }) => match compact_json_payload(payload).map(ToOwned::to_owned) {
                Some(data) => {
                    let (class, key) = delivery_fields(delivery);
                    self.handle_client_message_from_lifecycle(
                        player_id,
                        ClientMessage::GameDataRaw { data, class, key },
                        Arc::clone(source_lifecycle),
                    )
                    .await;
                    None
                }
                None => Some(COMPACT_JSON_REFUSAL.to_string()),
            },
            Ok(CompactClientFrame::Broadcast {
                encoding,
                delivery,
                codec: None,
                payload,
            }) => {
                let payload = frame_payload(frame, payload);
                self.handle_compact_game_data_binary_from_lifecycle(
                    player_id,
                    encoding,
                    payload,
                    Arc::clone(source_lifecycle),
                    delivery,
                )
                .await;
                None
            }
            Ok(CompactClientFrame::Addressed { .. })
                if !self.client_supports_addressed_binary(player_id) =>
            {
                Some(
                    "Addressed compact frames need the addressed_binary_game_data capability"
                        .to_string(),
                )
            }
            Ok(CompactClientFrame::Addressed {
                encoding,
                target_index,
                codec,
                payload,
            }) => {
                // An addressed JSON payload passes the same check. The relay
                // sends the one JSON value without the whitespace around it.
                // A codec body is opaque (#2057).
                let payload = match (encoding, codec) {
                    (GameDataEncoding::Json, None) => compact_json_payload(payload)
                        .map(|raw| Bytes::copy_from_slice(raw.get().as_bytes())),
                    _ => Some(frame_payload(frame, payload)),
                };
                match payload {
                    Some(payload) => {
                        self.handle_game_data_binary_with_lifecycle(
                            player_id,
                            encoding,
                            payload,
                            Some(Arc::clone(source_lifecycle)),
                            Some(AddressedTarget::SenderIndex(target_index)),
                            CompactDelivery::Reliable,
                            codec,
                        )
                        .await;
                        None
                    }
                    None => Some(COMPACT_JSON_REFUSAL.to_string()),
                }
            }
        }
    }

    /// Relay the binary payload of a compact broadcast frame (#2049) with its
    /// delivery class.
    pub(crate) async fn handle_compact_game_data_binary_from_lifecycle(
        &self,
        player_id: &PlayerId,
        encoding: GameDataEncoding,
        payload: Bytes,
        source_lifecycle: Arc<ClientLifecycle>,
        delivery: CompactDelivery,
    ) {
        self.handle_game_data_binary_with_lifecycle(
            player_id,
            encoding,
            payload,
            Some(source_lifecycle),
            None,
            delivery,
            None,
        )
        .await;
    }

    pub(crate) async fn handle_addressed_game_data_binary_from_lifecycle(
        &self,
        player_id: &PlayerId,
        encoding: GameDataEncoding,
        payload: Bytes,
        source_lifecycle: Arc<ClientLifecycle>,
        recipient: AddressedTarget,
    ) {
        self.handle_game_data_binary_with_lifecycle(
            player_id,
            encoding,
            payload,
            Some(source_lifecycle),
            Some(recipient),
            CompactDelivery::Reliable,
            None,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_game_data_binary_with_lifecycle(
        &self,
        player_id: &PlayerId,
        encoding: GameDataEncoding,
        payload: Bytes,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
        recipient: Option<AddressedTarget>,
        delivery: CompactDelivery,
        codec: Option<CompactCodecSection>,
    ) {
        let source_lifecycle =
            source_lifecycle.or_else(|| self.connection_manager.client_lifecycle(player_id));
        // Every refused codec frame ends the sender's codec stream (#2057),
        // only while that source socket still owns the ID (#826).
        let end_codec_stream = || {
            if codec.is_some() {
                self.connection_manager
                    .end_codec_stream(player_id, source_lifecycle.as_ref());
            }
        };
        let source_close = source_lifecycle.as_ref().and_then(|lifecycle| {
            self.connection_manager
                .close_signal_for_lifecycle(player_id, lifecycle)
        });
        if source_lifecycle.is_some() && source_close.is_none() {
            return;
        }
        // Per-encoding ceiling (issue #634): a configured
        // `security.max_game_data_bytes.<encoding>` replaces the global frame
        // cap for that encoding's raw payload bytes; absent knobs keep the
        // frame cap, byte-identical to the pre-#634 behavior (same cap value
        // AND the legacy rejection text below).
        let configured_cap = self
            .config
            .max_game_data_bytes
            .as_ref()
            .and_then(|limits| limits.cap_for(encoding));
        let cap = configured_cap.unwrap_or(self.config.max_message_size);
        if payload.len() > cap {
            // A rejection under the frame-cap fallback must stay
            // indistinguishable from the pre-#634 wire text; only a
            // per-encoding cap names the encoding.
            let (log_message, client_message) = match configured_cap {
                Some(_) => (
                    "Binary game data payload exceeds the maximum message size for its encoding",
                    format!(
                        "Binary payload exceeded maximum size for encoding {} ({} bytes)",
                        encoding.as_wire_str(),
                        cap
                    ),
                ),
                None => (
                    "Binary game data payload exceeds maximum message size",
                    format!(
                        "Binary payload exceeded maximum size ({} bytes)",
                        self.config.max_message_size
                    ),
                ),
            };
            tracing::warn!(
                %player_id,
                payload_size = payload.len(),
                max = cap,
                log_message
            );
            end_codec_stream();
            let _ = self
                .send_error_to_player_for_source(
                    player_id,
                    client_message,
                    Some(ErrorCode::MessageTooLarge),
                    source_lifecycle.as_ref(),
                )
                .await;
            return;
        }

        // Binary frames bypass the message router, so admitted frames record
        // liveness here (mirrors the text game-data lane). Validation comes
        // first, and rejected frames — oversized or over-budget — record no
        // liveness: a stream of rejected frames must not keep an otherwise
        // idle client or room alive indefinitely.
        let Some(source_gate) = while_relay_open(
            source_close.as_ref(),
            lock_relay_lifecycle(source_lifecycle.as_ref()),
        )
        .await
        else {
            return;
        };
        if !self.relay_source_is_current(player_id, source_lifecycle.as_ref()) {
            return;
        }
        if let Some(room_id) = self.get_client_room(player_id).await {
            if let Some(section) = codec {
                if let Err(refusal) = self
                    .connection_manager
                    .check_codec_frame(player_id, &room_id, section)
                {
                    drop(source_gate);
                    end_codec_stream();
                    let _ = self
                        .send_error_to_player_for_source(
                            player_id,
                            refusal.to_string(),
                            Some(ErrorCode::InvalidInput),
                            source_lifecycle.as_ref(),
                        )
                        .await;
                    return;
                }
            }
            let addressed = match recipient {
                None => None,
                Some(target) => {
                    // A compact frame names its target by sender index
                    // (#2049): only the current incarnation resolves, and
                    // its generation pins that incarnation for delivery.
                    let resolved = match target {
                        AddressedTarget::Player(recipient) => (recipient != *player_id)
                            .then(|| {
                                self.connection_manager
                                    .addressed_target_generation(&recipient, &room_id, encoding)
                            })
                            .flatten()
                            .map(|generation| (recipient, generation)),
                        AddressedTarget::SenderIndex(index) => self
                            .connection_manager
                            .addressed_sender_index_target(&room_id, index, encoding)
                            .filter(|(recipient, _)| recipient != player_id),
                    };
                    // A codec frame needs a target that negotiated its
                    // codec (#2057).
                    let resolved = resolved.filter(|(recipient, _)| {
                        codec.is_none_or(|section| {
                            self.connection_manager
                                .game_data_codecs(recipient)
                                .contains(section.codec)
                        })
                    });
                    let Some((recipient, generation)) = resolved else {
                        drop(source_gate);
                        end_codec_stream();
                        let _ = self
                            .send_error_to_player_for_source(
                                player_id,
                                "Addressed binary target is unavailable in this room".into(),
                                Some(ErrorCode::InvalidInput),
                                source_lifecycle.as_ref(),
                            )
                            .await;
                        return;
                    };
                    // Only a resolved target reaches the pause, so a test that
                    // waits for it knows that the resolution succeeded.
                    #[cfg(all(test, signal_fish_repository_tests))]
                    pause_relay_admission(player_id, RelayAdmissionStage::AddressedTargetResolved)
                        .await;
                    Some((recipient, generation))
                }
            };
            // Sender-side relay byte budget (issue #519) plus the room's
            // aggregate ceiling (issue #530): charge the binary payload
            // before the fan-out, mirroring the text lane.
            let Some(admission) = while_relay_open(
                source_close.as_ref(),
                self.check_and_charge_relay_bytes(
                    player_id,
                    &room_id,
                    encoding,
                    payload.len() as u64,
                ),
            )
            .await
            else {
                return;
            };
            if let Err(e) = admission {
                // The refusal reply locks the source gate itself; it is sent
                // only after this frame's admission released it.
                drop(source_gate);
                end_codec_stream();
                let _ = self
                    .send_error_to_player_for_source(
                        player_id,
                        e.to_string(),
                        Some(ErrorCode::RateLimitExceeded),
                        source_lifecycle.as_ref(),
                    )
                    .await;
                return;
            }
            // Only charged frames refresh liveness. The lifecycle still
            // pins the incumbent, and close can interrupt pending storage.
            if while_relay_open(
                source_close.as_ref(),
                self.refresh_client_activity(player_id),
            )
            .await
            .is_none()
            {
                return;
            }
            let connection_manager = &self.connection_manager;
            let expected_room = room_id;
            let expected_epoch = connection_manager
                .current_relay_stamp_in_room(player_id, &room_id)
                .map(|stamp| stamp.epoch);
            let source_ref = &source_lifecycle;
            let metrics = &self.metrics;
            let mut build_message = one_shot_message_builder(move || {
                if let Some((recipient, generation)) = addressed {
                    if connection_manager
                        .current_relay_stamp_in_room(player_id, &expected_room)
                        .map(|stamp| stamp.epoch)
                        != expected_epoch
                    {
                        return None;
                    }
                    if connection_manager.addressed_target_generation(
                        &recipient,
                        &expected_room,
                        encoding,
                    ) != Some(generation)
                    {
                        return None;
                    }
                    let stamp = connection_manager.next_addressed_receipt(
                        player_id,
                        &expected_room,
                        source_ref.as_ref()?,
                    )?;
                    if let Some(section) = codec {
                        metrics.increment_codec_frames_relayed(section.codec);
                    }
                    return Some(ServerMessage::AddressedGameDataBinary {
                        from_player: *player_id,
                        recipient,
                        room_id: expected_room,
                        encoding,
                        payload,
                        receipt: stamp.seq,
                        epoch: stamp.epoch,
                        sender_index: stamp.sender_index,
                        codec,
                    });
                }
                let (stamp, codec) = match codec {
                    None => (
                        connection_manager.next_relay_stamp_at_epoch(
                            player_id,
                            &expected_room,
                            expected_epoch,
                            source_ref.as_ref(),
                        )?,
                        None,
                    ),
                    Some(section) => {
                        let (stamp, relay) = connection_manager.next_codec_relay_stamp_at_epoch(
                            player_id,
                            &expected_room,
                            expected_epoch,
                            source_ref.as_ref(),
                            section,
                        )?;
                        metrics.increment_codec_frames_relayed(section.codec);
                        (stamp, Some(relay))
                    }
                };
                let (class, key) = delivery_fields(delivery);
                Some(ServerMessage::GameDataBinary {
                    from_player: *player_id,
                    encoding,
                    payload,
                    seq: Some(stamp.seq),
                    epoch: Some(stamp.epoch),
                    class,
                    key,
                    sender_index: Some(stamp.sender_index),
                    codec,
                })
            });
            #[cfg(all(test, signal_fish_repository_tests))]
            pause_relay_admission(player_id, RelayAdmissionStage::StampBoundary).await;
            self.broadcast_game_data_with(
                player_id,
                &room_id,
                source_gate,
                source_lifecycle.as_ref(),
                source_close.as_ref(),
                &mut build_message,
            )
            .await;
        } else {
            // Roomless frames keep their pre-existing liveness contract: the
            // frame was validly sized and is answered with NOT_IN_ROOM.
            if while_relay_open(
                source_close.as_ref(),
                self.refresh_client_activity(player_id),
            )
            .await
            .is_none()
            {
                return;
            }
            drop(source_gate);
            // See the text-lane rationale above: an unseated sender must be
            // able to observe the rejection, not infer it from silence.
            let _ = self
                .send_error_to_player_for_source(
                    player_id,
                    "Not in a room".to_string(),
                    Some(ErrorCode::NotInRoom),
                    source_lifecycle.as_ref(),
                )
                .await;
        }
    }

    /// Broadcast one relayed game-data message (already stamped with its
    /// per-(sender, room) `seq` — text and binary share the single counter on
    /// the sender's `ClientConnection`) to the rest of the room.
    ///
    /// The stamp is carried inside the shared message envelope, so this layer
    /// — and the [`MessageCoordinator`](crate::coordination::MessageCoordinator)
    /// below it — stays protocol-version-agnostic: per-recipient gating
    /// (stripping `seq` for pre-v3 recipients) happens at serialization time
    /// in `websocket::sending`, where every other per-recipient wire decision
    /// (binary vs JSON-fallback encoding) already lives. Because the stamp is
    /// an ordinary serde field of `ServerMessage`, it also survives the
    /// cross-instance bus (`distributed::SequencedMessage` serializes the
    /// whole message); the in-memory single-instance coordinator is the only
    /// production backend today, so no remote instance can re-stamp or lose it.
    ///
    /// `source_gate` is the sender's held source lifecycle gate: it stays
    /// held across admission and stamp/enqueue and is released before any
    /// backpressured completion is awaited (issue #686). `None` keeps the
    /// legacy ungated shape for the no-lifecycle test entries.
    async fn broadcast_game_data_with<'a>(
        &self,
        player_id: &PlayerId,
        room_id: &RoomId,
        source_gate: Option<tokio::sync::MutexGuard<'a, ()>>,
        source_lifecycle: Option<&'a Arc<ClientLifecycle>>,
        source_close: Option<&ConnectionCloseSignal>,
        build_message: &mut (dyn FnMut() -> Option<ServerMessage> + Send),
    ) {
        if let Err(e) = self
            .start_game_data_broadcast(
                player_id,
                room_id,
                build_message,
                source_gate,
                source_lifecycle,
                source_close,
            )
            .await
        {
            tracing::error!(
                %player_id,
                %room_id,
                error = %e,
                "Failed to broadcast game data to room"
            );
        }
    }

    /// Drive the production metric and the gated coordinator handoff. The
    /// caller holds the source lifecycle gate across admission and
    /// stamp/enqueue; the gate is released before any backpressured
    /// completion is awaited (issue #686).
    async fn start_game_data_broadcast<'a>(
        &self,
        player_id: &PlayerId,
        room_id: &RoomId,
        build_message: &mut (dyn FnMut() -> Option<ServerMessage> + Send),
        mut source_gate: Option<tokio::sync::MutexGuard<'a, ()>>,
        source_lifecycle: Option<&'a Arc<ClientLifecycle>>,
        source_close: Option<&ConnectionCloseSignal>,
    ) -> anyhow::Result<()> {
        // Acceptance-time semantics, deliberately counted BEFORE the
        // builder runs: the increment doubles as the synchronization marker
        // that a broadcast was accepted (contention tests observe
        // `game_data_messages` moving while the builder has not been consumed
        // yet), so it also covers accepted-but-cancelled builds (unseated
        // sender / stamp exhaustion). Delivery attempts are counted separately
        // by the coordinator metrics. This differs from `signals_relayed`,
        // which is counted at dispatch after every gate (signaling.rs) — the
        // two families are intentionally not interchangeable.
        self.metrics.increment_game_data_messages();
        let coordinator = self.message_coordinator.as_ref();
        use crate::coordination::{ImmediateGameDataBroadcast, RelayEnqueueOutcome};
        loop {
            let wait = match coordinator.try_broadcast_to_room_except_with_borrowed_owned_message(
                room_id,
                player_id,
                build_message,
            ) {
                ImmediateGameDataBroadcast::Complete => return Ok(()),
                ImmediateGameDataBroadcast::Pending(completion) => {
                    drop(source_gate);
                    completion.await;
                    return Ok(());
                }
                ImmediateGameDataBroadcast::OrderingBlocked(wait) => wait,
                ImmediateGameDataBroadcast::Unavailable => {
                    let outcome = coordinator
                        .enqueue_relay_broadcast_after_contention_with_close(
                            room_id,
                            player_id,
                            source_close,
                            build_message,
                        )
                        .await;
                    match outcome {
                        RelayEnqueueOutcome::Finished(result) => return result,
                        RelayEnqueueOutcome::AwaitFinish(completion) => {
                            drop(source_gate);
                            return completion.await;
                        }
                        RelayEnqueueOutcome::OrderingBlocked(wait) => wait,
                    }
                }
            };
            drop(source_gate.take());
            let wait_and_reacquire = async {
                wait.await;
                lock_relay_lifecycle(source_lifecycle).await
            };
            let Some(guard) = while_relay_open(source_close, wait_and_reacquire).await else {
                return Ok(());
            };
            source_gate = guard;
            if !self.relay_source_is_current(player_id, source_lifecycle) {
                return Ok(());
            }
        }
    }
}

async fn lock_relay_lifecycle(
    lifecycle: Option<&Arc<ClientLifecycle>>,
) -> Option<tokio::sync::MutexGuard<'_, ()>> {
    match lifecycle {
        Some(lifecycle) => Some(lifecycle.lock().await),
        None => None,
    }
}

/// Stop pending admission on the sender's close without rolling back a budget
/// charge or activity write that completed before cancellation.
async fn while_relay_open<T>(
    source_close: Option<&ConnectionCloseSignal>,
    work: impl Future<Output = T>,
) -> Option<T> {
    match source_close {
        Some(close) => close.while_open(work).await,
        None => Some(work.await),
    }
}

/// Drive the production metric, one-shot adapter, and the ungated
/// coordinator handoff. Compatibility entry for direct-coordinator tests;
/// the production lanes use the gated `EnhancedGameServer`
/// `broadcast_game_data_with` method above.
#[cfg(any(test, feature = "allocation-tracking"))]
pub async fn broadcast_game_data_with<F>(
    message_coordinator: &dyn crate::coordination::MessageCoordinator,
    metrics: &crate::metrics::ServerMetrics,
    player_id: &PlayerId,
    room_id: &RoomId,
    build_message: F,
) -> anyhow::Result<()>
where
    F: FnOnce() -> Option<ServerMessage> + Send,
{
    metrics.increment_game_data_messages();
    let mut build_message = one_shot_message_builder(build_message);
    use crate::coordination::{ImmediateGameDataBroadcast, RelayEnqueueOutcome};
    loop {
        match message_coordinator.try_broadcast_to_room_except_with_borrowed_owned_message(
            room_id,
            player_id,
            &mut build_message,
        ) {
            ImmediateGameDataBroadcast::Complete => return Ok(()),
            ImmediateGameDataBroadcast::Pending(completion) => {
                completion.await;
                return Ok(());
            }
            ImmediateGameDataBroadcast::OrderingBlocked(wait) => wait.await,
            ImmediateGameDataBroadcast::Unavailable => {
                match message_coordinator
                    .enqueue_relay_broadcast_after_contention(
                        room_id,
                        player_id,
                        &mut build_message,
                    )
                    .await
                {
                    RelayEnqueueOutcome::Finished(result) => return result,
                    RelayEnqueueOutcome::AwaitFinish(completion) => return completion.await,
                    RelayEnqueueOutcome::OrderingBlocked(wait) => wait.await,
                }
            }
        }
    }
}

/// The payload of one text game-data relay (#1929): a decoded tree, or the
/// JSON text as the client sent it.
pub(crate) enum TextGameDataPayload {
    /// Decoded by the typed parse. The relay writes it in serde_json's form.
    Value(serde_json::Value),
    /// Kept as received by the fast relay parse. The relay writes it as is.
    Raw(Box<serde_json::value::RawValue>),
}

impl TextGameDataPayload {
    /// The payload bytes that the JSON cap and the relay budgets charge: the
    /// canonical JSON length of a decoded tree, or the length of the text as
    /// received, which is also the length that the relay sends.
    fn charged_len(&self) -> usize {
        match self {
            Self::Value(value) => game_data_json_len(value),
            Self::Raw(raw) => raw.get().len(),
        }
    }

    fn into_message(
        self,
        from_player: PlayerId,
        stamp: super::connection_manager::RelayStamp,
        class: Option<DeliveryClass>,
        key: Option<u32>,
    ) -> ServerMessage {
        match self {
            Self::Value(data) => ServerMessage::GameData {
                from_player,
                data,
                seq: Some(stamp.seq),
                epoch: Some(stamp.epoch),
                class,
                key,
                sender_index: Some(stamp.sender_index),
            },
            Self::Raw(data) => ServerMessage::GameDataRaw {
                from_player,
                data,
                seq: Some(stamp.seq),
                epoch: Some(stamp.epoch),
                class,
                key,
                sender_index: Some(stamp.sender_index),
            },
        }
    }
}

/// The payload of a decoded compact frame as a shared slice of the frame.
/// The codec gives the payload as the rest of the frame, so it is the
/// frame's suffix of the same length; no copy is made.
fn frame_payload(frame: &Bytes, payload: &[u8]) -> Bytes {
    frame.slice(frame.len().saturating_sub(payload.len())..)
}

/// The refusal text for a compact `enc=json` payload that fails the relay
/// payload check (#2049).
/// The refusal of a codec frame (#2057) from a connection without the
/// `game_data_codecs` capability: the base protocol's text for header bit 7.
const COMPACT_RESERVED_BIT_REFUSAL: &str =
    "Invalid compact game data frame: compact frame header has the reserved bit set";

const COMPACT_JSON_REFUSAL: &str =
    "Compact JSON payload must be one JSON value with no repeated object key";

/// The target of an addressed binary frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddressedTarget {
    /// A legacy addressed frame names the recipient's player id.
    Player(PlayerId),
    /// A compact addressed frame names the recipient's current sender index
    /// (#2049).
    SenderIndex(u32),
}

/// The `class` and `key` fields of a relayed message for a compact delivery
/// (#2049). A reliable compact frame omits the class, like a text frame that
/// names no class, so its JSON fallback keeps the legacy bytes.
pub(crate) const fn delivery_fields(
    delivery: CompactDelivery,
) -> (Option<DeliveryClass>, Option<u32>) {
    match delivery {
        CompactDelivery::Reliable => (None, None),
        CompactDelivery::Latest { key } => (Some(DeliveryClass::Latest), Some(key)),
        CompactDelivery::Volatile => (Some(DeliveryClass::Volatile), None),
    }
}

/// Count canonical JSON value bytes without formatting string escapes or integers.
pub(super) fn game_data_json_len(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::String(value) => json_string_len(value),
        serde_json::Value::Array(values) => {
            values.iter().enumerate().fold(2, |size, (index, value)| {
                size.saturating_add(usize::from(index != 0))
                    .saturating_add(game_data_json_len(value))
            })
        }
        serde_json::Value::Object(values) => {
            values
                .iter()
                .enumerate()
                .fold(2, |size, (index, (key, value))| {
                    size.saturating_add(usize::from(index != 0))
                        .saturating_add(json_string_len(key))
                        .saturating_add(1)
                        .saturating_add(game_data_json_len(value))
                })
        }
        serde_json::Value::Number(value) => {
            if let Some(value) = value.as_u64() {
                integer_json_len(value)
            } else if let Some(value) = value.as_i64() {
                1_usize.saturating_add(integer_json_len(value.unsigned_abs()))
            } else {
                canonical_json_len(value)
            }
        }
        serde_json::Value::Null => 4,
        serde_json::Value::Bool(true) => 4,
        serde_json::Value::Bool(false) => 5,
    }
}

/// Count the decimal digits of one unsigned JSON integer.
fn integer_json_len(value: u64) -> usize {
    usize::try_from(value.checked_ilog10().unwrap_or(0))
        .unwrap_or(usize::MAX)
        .saturating_add(1)
}

/// Count JSON escapes while skipping eight ordinary UTF-8 bytes at a time.
fn json_string_len(value: &str) -> usize {
    let mut size = value.len().saturating_add(2);
    let mut remaining = value.as_bytes();
    while let Some((chunk, rest)) = remaining.split_first_chunk::<8>() {
        let word = u64::from_le_bytes(*chunk);
        if contains_zero_byte(word & 0xe0e0_e0e0_e0e0_e0e0)
            || contains_zero_byte(word ^ 0x2222_2222_2222_2222)
            || contains_zero_byte(word ^ 0x5c5c_5c5c_5c5c_5c5c)
        {
            size = size.saturating_add(json_escape_overhead(chunk));
        }
        remaining = rest;
    }
    size.saturating_add(json_escape_overhead(remaining))
}

/// Detect a zero byte with independent high bits; subtraction may borrow between bytes.
fn contains_zero_byte(word: u64) -> bool {
    word.wrapping_sub(0x0101_0101_0101_0101) & !word & 0x8080_8080_8080_8080 != 0
}

/// Count the extra bytes for at most one eight-byte fragment.
fn json_escape_overhead(fragment: &[u8]) -> usize {
    fragment
        .iter()
        .map(|byte| match byte {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => 1,
            0..=31 => 5,
            _ => 0,
        })
        .sum()
}

pub(super) fn one_shot_message_builder<F>(build_message: F) -> impl FnMut() -> Option<ServerMessage>
where
    F: FnOnce() -> Option<ServerMessage>,
{
    let mut build_message = Some(build_message);
    move || build_message.take().and_then(|build| build())
}
