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

#[cfg(test)]
mod tests {
    use crate::config::{
        CoordinationConfig, GameDataBytesLimits, MetricsConfig, ProtocolConfig, RelayTypeConfig,
        SessionConfig, TransportSecurityConfig, TurnConfig,
    };
    use crate::database::{DatabaseConfig, InMemoryDatabase};
    use crate::protocol::compact::{
        encode_compact_client_frame, CompactClientFrame, CompactDelivery,
    };
    use crate::protocol::{
        ClientMessage, ConnectionInfo, DeliveryClass, ErrorCode, GameDataEncoding, PlayerId,
        RoomOperationRequest, ServerMessage, Topology, Transport,
    };
    use crate::server::{EnhancedGameServer, NegotiatedProtocol, ServerConfig};
    use bytes::Bytes;
    use std::collections::HashSet;
    use std::net::SocketAddr;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration as StdDuration;
    use tokio::sync::mpsc;
    use tokio::time::{advance, timeout, Duration};

    async fn create_test_server() -> Arc<EnhancedGameServer> {
        create_test_server_with_config(ServerConfig {
            max_connections_per_ip: 32,
            ..ServerConfig::default()
        })
        .await
    }

    async fn create_test_server_with_config(config: ServerConfig) -> Arc<EnhancedGameServer> {
        EnhancedGameServer::new(
            config,
            ProtocolConfig::default(),
            RelayTypeConfig::default(),
            SessionConfig::default(),
            TurnConfig::default(),
            DatabaseConfig::InMemory,
            MetricsConfig::default(),
            CoordinationConfig::default(),
            TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await
        .expect("failed to construct test server")
    }

    /// #1559: activity must wait behind the source connection transition.
    #[tokio::test(start_paused = true)]
    async fn routed_frame_waits_for_its_source_before_refreshing_activity() {
        let server = create_test_server().await;
        let player = uuid::Uuid::new_v4();
        let (sender, mut receiver) = mpsc::channel(16);
        server.connect_client(player, sender).await;
        let lifecycle = server.connection_manager.client_lifecycle(&player).unwrap();
        let guard = lifecycle.lock().await;
        advance(Duration::from_secs(1)).await;
        let before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        let mut frame = Box::pin(server.handle_client_message_from_lifecycle(
            &player,
            ClientMessage::Ping,
            lifecycle.clone(),
        ));
        assert!(futures_util::poll!(&mut frame).is_pending());
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            before,
            "a frame waiting behind a source transition must not refresh storage"
        );
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![player],
            "pending source traffic cannot refresh a closing or changing connection"
        );
        drop(guard);
        frame.await;
        assert!(server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5))
            .is_empty());
        let response = receiver.try_recv().unwrap();
        assert!(matches!(response.as_ref(), ServerMessage::Pong));
    }

    #[tokio::test(start_paused = true)]
    async fn routed_frame_rejects_a_source_replaced_while_waiting_for_activity() {
        let server = create_test_server().await;
        let player = uuid::Uuid::new_v4();
        let (sender, _receiver) = mpsc::channel(16);
        server.connect_client(player, sender).await;
        let lifecycle = server.connection_manager.client_lifecycle(&player).unwrap();
        let guard = lifecycle.lock().await;
        let before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        let mut frame = Box::pin(server.handle_client_message_from_lifecycle(
            &player,
            ClientMessage::Ping,
            lifecycle.clone(),
        ));
        assert!(futures_util::poll!(&mut frame).is_pending());
        let (replacement, mut receiver) = mpsc::channel(16);
        server.connect_client(player, replacement).await;
        advance(Duration::from_secs(1)).await;
        drop(guard);
        frame.await;
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            before
        );
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![player]
        );
        let pending = receiver.try_recv();
        assert!(matches!(pending, Err(mpsc::error::TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn routed_activity_retains_the_source_gate_through_room_persistence() {
        let server = create_test_server().await;
        let player = uuid::Uuid::new_v4();
        let (sender, mut receiver) = mpsc::channel(16);
        server.connect_client(player, sender).await;
        let room = server
            .database
            .create_room(
                "activity-fence".into(),
                None,
                2,
                false,
                player,
                "relay".into(),
                "test".into(),
                None,
            )
            .await
            .unwrap();
        server.assign_client_to_room(&player, room.id).await;
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .unwrap();
        let storage = database.hold_room_writes_for_test().await;
        let lifecycle = server.connection_manager.client_lifecycle(&player).unwrap();
        let mut frame = Box::pin(server.handle_client_message_from_lifecycle(
            &player,
            ClientMessage::Ping,
            lifecycle.clone(),
        ));
        assert!(futures_util::poll!(&mut frame).is_pending());
        let mut transition = Box::pin(lifecycle.lock());
        assert!(
            futures_util::poll!(&mut transition).is_pending(),
            "room activity persistence must retain the source gate"
        );
        drop(transition);
        drop(storage);
        frame.await;
        let response = receiver.try_recv().unwrap();
        assert!(matches!(response.as_ref(), ServerMessage::Pong));
        assert!(futures_util::poll!(&mut Box::pin(lifecycle.lock())).is_ready());
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn closing_websocket_control_frame_stops_waiting_to_refresh_activity() {
        let server = create_test_server().await;
        let player = uuid::Uuid::new_v4();
        let (sender, _receiver) = mpsc::channel(16);
        server.connect_client(player, sender).await;
        let lifecycle = server.connection_manager.client_lifecycle(&player).unwrap();
        let guard = lifecycle.lock().await;
        let before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        let mut activity = Box::pin(
            server.record_transport_activity_from_lifecycle(&player, Arc::clone(&lifecycle)),
        );
        assert!(futures_util::poll!(activity.as_mut()).is_pending());

        assert!(server
            .connection_manager
            .request_close_for(&player, crate::coordination::CloseReason::Unregistered));
        timeout(Duration::from_millis(10), activity)
            .await
            .expect("close must end the transport activity wait before admission");
        drop(guard);
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            before
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failed_heartbeat_persistence_retries_before_the_throttle_deadline() {
        for failed_update in ["player", "room"] {
            let server = create_test_server().await;
            let player = uuid::Uuid::new_v4();
            let (sender, _receiver) = mpsc::channel(16);
            server.connect_client(player, sender).await;
            server
                .handle_join_room(
                    &player,
                    "heartbeat-error".into(),
                    Some("ERROR1".into()),
                    "Host".into(),
                    Some(2),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await;
            let room_id = server.get_client_room(&player).await.unwrap();
            let database = server
                .database
                .as_any()
                .downcast_ref::<InMemoryDatabase>()
                .unwrap();
            database
                .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_hours(2))
                .await;
            match failed_update {
                "player" => database.fail_next_player_heartbeat_for_test(),
                "room" => database.fail_next_room_heartbeat_for_test(),
                _ => unreachable!(),
            }
            server.maybe_update_last_seen(&player).await;
            assert_eq!(server.metrics.heartbeat_updates.load(Ordering::Relaxed), 1);
            server.maybe_update_last_seen(&player).await;
            assert_eq!(
                server.metrics.heartbeat_updates.load(Ordering::Relaxed),
                2,
                "retry {failed_update} persistence immediately"
            );
            server.maybe_update_last_seen(&player).await;
            assert_eq!(server.metrics.heartbeat_updates.load(Ordering::Relaxed), 2);
            assert!(server
                .database
                .cleanup_expired_rooms(
                    jiff::SignedDuration::from_mins(5),
                    jiff::SignedDuration::from_hours(1),
                    &HashSet::new(),
                )
                .await
                .unwrap()
                .is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn canceled_room_refresh_does_not_consume_the_heartbeat_window() {
        for previously_updated in [false, true] {
            let server = create_test_server().await;
            let player = uuid::Uuid::new_v4();
            let (sender, _receiver) = mpsc::channel(16);
            server.connect_client(player, sender).await;
            server
                .handle_join_room(
                    &player,
                    "heartbeat-retry".into(),
                    Some("RETRY1".into()),
                    "Host".into(),
                    Some(2),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await;
            let room_id = server.get_client_room(&player).await.unwrap();
            if previously_updated {
                server.maybe_update_last_seen(&player).await;
                advance(server.config.heartbeat_throttle).await;
            }
            let database = server
                .database
                .as_any()
                .downcast_ref::<InMemoryDatabase>()
                .unwrap();
            database
                .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_hours(2))
                .await;
            let before = server
                .database
                .get_room_by_id(&room_id)
                .await
                .unwrap()
                .unwrap()
                .last_activity;
            let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
            let held_rooms = database.hold_room_writes_for_test().await;
            let mut refresh = Box::pin(server.maybe_update_last_seen(&player));
            assert!(futures_util::poll!(&mut refresh).is_pending());
            assert_eq!(
                server.metrics.heartbeat_updates.load(Ordering::Relaxed),
                updates_before + 1
            );
            drop(refresh);
            drop(held_rooms);
            server.maybe_update_last_seen(&player).await;
            let after = server
                .database
                .get_room_by_id(&room_id)
                .await
                .unwrap()
                .unwrap();
            assert!(
                after.last_activity > before,
                "the next frame must retry canceled room activity: previous={previously_updated}"
            );
            assert_eq!(
                server.metrics.heartbeat_updates.load(Ordering::Relaxed),
                updates_before + 2
            );
            server.maybe_update_last_seen(&player).await;
            assert_eq!(
                server.metrics.heartbeat_updates.load(Ordering::Relaxed),
                updates_before + 2,
                "successful refresh starts the throttle window"
            );
            assert!(server
                .database
                .cleanup_expired_rooms(
                    jiff::SignedDuration::from_mins(5),
                    jiff::SignedDuration::from_hours(1),
                    &HashSet::new(),
                )
                .await
                .unwrap()
                .is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn oversized_binary_payload_does_not_refresh_client_or_room_liveness() {
        let server = create_test_server_with_config(ServerConfig {
            heartbeat_throttle: StdDuration::ZERO,
            max_connections_per_ip: 32,
            max_message_size: 128,
            max_signal_bytes: 4,
            max_connection_info_bytes: 4,
            ..ServerConfig::default()
        })
        .await;
        let (sender, mut receiver) = mpsc::channel(4);
        let player_id = server
            .connection_manager
            .register_client(
                sender,
                crate::coordination::ConnectionCloseSignal::detached(),
                "127.0.0.1:45002".parse().unwrap(),
                server.instance_id,
            )
            .await
            .expect("client registration");
        let room = server
            .database
            .create_room(
                "invalid-binary-liveness".to_string(),
                Some("BINBAD".to_string()),
                2,
                true,
                player_id,
                "relay".to_string(),
                "test".to_string(),
                None,
            )
            .await
            .expect("room creation");
        server
            .connection_manager
            .assign_client_to_room(&player_id, room.id)
            .await;
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .expect("test server uses in-memory storage");
        database
            .backdate_room_activity_for_test(&room.id, jiff::SignedDuration::from_mins(5))
            .await;
        let room_activity_before = server
            .database
            .get_room_by_id(&room.id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;

        advance(Duration::from_millis(25)).await;
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![player_id],
            "client should be stale before the rejected payload"
        );

        server
            .handle_game_data_binary(
                &player_id,
                GameDataEncoding::MessagePack,
                Bytes::from(vec![b'1'; 129]),
            )
            .await;

        let response = receiver.recv().await.expect("oversize error is delivered");
        assert!(matches!(
            response.as_ref(),
            ServerMessage::Error {
                error_code: Some(crate::protocol::ErrorCode::MessageTooLarge),
                ..
            }
        ));
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![player_id],
            "a rejected payload must not keep an inactive client alive"
        );
        let room_activity_after = server
            .database
            .get_room_by_id(&room.id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        assert_eq!(
            room_activity_after, room_activity_before,
            "a rejected payload must not keep an inactive room alive"
        );
    }

    fn compact_json_payload_of_len(len: usize) -> String {
        const PREFIX: &str = "{\"d\":\"";
        const SUFFIX: &str = "\"}";
        let fill = len - PREFIX.len() - SUFFIX.len();
        format!("{PREFIX}{}{SUFFIX}", "x".repeat(fill))
    }

    fn negotiate_v3_compact(server: &EnhancedGameServer, player_id: &PlayerId) {
        server.set_client_protocol(
            player_id,
            NegotiatedProtocol {
                version: 3,
                transports: vec![Transport::Relay],
                topologies: vec![Topology::Relay],
            },
        );
        server.set_client_compact_game_data(player_id, true);
    }

    async fn send_compact_json_frame(
        server: &Arc<EnhancedGameServer>,
        player_id: &PlayerId,
        payload: &str,
    ) {
        let mut wire = Vec::new();
        encode_compact_client_frame(
            &CompactClientFrame::Broadcast {
                encoding: GameDataEncoding::Json,
                delivery: CompactDelivery::Reliable,
                codec: None,
                payload: payload.as_bytes(),
            },
            &mut wire,
        )
        .expect("compact JSON frame encodes");
        let lifecycle = server
            .connection_manager
            .client_lifecycle(player_id)
            .expect("sender lifecycle");
        server
            .handle_compact_game_data_frame_from_lifecycle(player_id, Bytes::from(wire), lifecycle)
            .await;
    }

    async fn register_room_liveness_client(
        server: &Arc<EnhancedGameServer>,
        port: u16,
        game_name: &str,
        room_code: &str,
    ) -> (
        PlayerId,
        mpsc::Receiver<Arc<ServerMessage>>,
        crate::protocol::RoomId,
    ) {
        let (sender, mut receiver) = mpsc::channel(16);
        let player_id = server
            .connection_manager
            .register_client(
                sender,
                crate::coordination::ConnectionCloseSignal::detached(),
                format!("127.0.0.1:{port}").parse().unwrap(),
                server.instance_id,
            )
            .await
            .expect("client registration");
        negotiate_v3_compact(server, &player_id);
        let room = server
            .database
            .create_room(
                game_name.to_string(),
                Some(room_code.to_string()),
                2,
                true,
                player_id,
                "relay".to_string(),
                "test".to_string(),
                None,
            )
            .await
            .expect("room creation");
        server
            .connection_manager
            .assign_client_to_room(&player_id, room.id)
            .await;
        match receiver.try_recv() {
            Ok(message) => panic!("room setup must send no client response: {message:?}"),
            Err(mpsc::error::TryRecvError::Empty) => {}
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("room setup channel closed unexpectedly")
            }
        }
        (player_id, receiver, room.id)
    }

    async fn assert_room_liveness_unchanged(
        server: &Arc<EnhancedGameServer>,
        player_id: &PlayerId,
        room_id: &crate::protocol::RoomId,
        room_activity_before: jiff::Timestamp,
        updates_before: u64,
        skipped_before: u64,
        context: &str,
    ) {
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            updates_before,
            "{context}: refused frame must not attempt a last_seen update"
        );
        assert_eq!(
            server.metrics.heartbeat_skipped.load(Ordering::Relaxed),
            skipped_before,
            "{context}: refused frame must not enter the heartbeat throttle path"
        );
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![*player_id],
            "{context}: refused frame must not refresh client activity"
        );
        let room_activity_after = server
            .database
            .get_room_by_id(room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        assert_eq!(
            room_activity_after, room_activity_before,
            "{context}: refused frame must not refresh room activity"
        );
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn json_game_data_refusals_do_not_refresh_client_or_room_liveness() {
        struct CapCase {
            name: &'static str,
            max_message_size: usize,
            limits: Option<GameDataBytesLimits>,
            cap: usize,
        }

        let cases = [
            CapCase {
                name: "absent max_game_data_bytes",
                max_message_size: 128,
                limits: None,
                cap: 128,
            },
            CapCase {
                name: "configured json cap",
                max_message_size: 512,
                limits: Some(GameDataBytesLimits {
                    json: Some(64),
                    ..Default::default()
                }),
                cap: 64,
            },
        ];

        for (index, case) in cases.into_iter().enumerate() {
            let server = create_test_server_with_config(ServerConfig {
                heartbeat_throttle: StdDuration::ZERO,
                max_connections_per_ip: 32,
                max_message_size: case.max_message_size,
                max_signal_bytes: 4,
                max_connection_info_bytes: 4,
                max_game_data_bytes: case.limits,
                ..ServerConfig::default()
            })
            .await;
            let (player_id, mut receiver, room_id) = register_room_liveness_client(
                &server,
                45_020 + u16::try_from(index).unwrap(),
                &format!("json-refusal-{index}"),
                &format!("JREF{index:02}"),
            )
            .await;
            let database = server
                .database
                .as_any()
                .downcast_ref::<InMemoryDatabase>()
                .expect("test server uses in-memory storage");
            database
                .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
                .await;
            let room_activity_before = server
                .database
                .get_room_by_id(&room_id)
                .await
                .expect("room lookup")
                .expect("room exists")
                .last_activity;

            advance(Duration::from_millis(25)).await;
            assert_eq!(
                server
                    .connection_manager
                    .collect_expired_clients(StdDuration::from_millis(5)),
                vec![player_id],
                "{}: client should be stale before the refused frame",
                case.name
            );
            let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
            let skipped_before = server.metrics.heartbeat_skipped.load(Ordering::Relaxed);

            let payload = compact_json_payload_of_len(case.cap + 1);
            send_compact_json_frame(&server, &player_id, &payload).await;
            let response = timeout(Duration::from_secs(1), receiver.recv())
                .await
                .expect("refusal arrives before the deadline")
                .expect("response channel remains open");
            assert!(
                matches!(
                    response.as_ref(),
                    ServerMessage::Error {
                        error_code: Some(ErrorCode::MessageTooLarge),
                        ..
                    }
                ),
                "{}: expected MESSAGE_TOO_LARGE, got {response:?}",
                case.name
            );
            assert_room_liveness_unchanged(
                &server,
                &player_id,
                &room_id,
                room_activity_before,
                updates_before,
                skipped_before,
                case.name,
            )
            .await;
        }

        let server = create_test_server_with_config(ServerConfig {
            heartbeat_throttle: StdDuration::ZERO,
            max_connections_per_ip: 32,
            max_message_size: 512,
            max_signal_bytes: 4,
            max_connection_info_bytes: 4,
            ..ServerConfig::default()
        })
        .await;
        let (player_id, mut receiver, room_id) =
            register_room_liveness_client(&server, 45_030, "invalid-class-liveness", "ICLS01")
                .await;
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .expect("test server uses in-memory storage");
        database
            .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
            .await;
        let room_activity_before = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        advance(Duration::from_millis(25)).await;
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![player_id]
        );
        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        let skipped_before = server.metrics.heartbeat_skipped.load(Ordering::Relaxed);
        let lifecycle = server
            .connection_manager
            .client_lifecycle(&player_id)
            .expect("sender lifecycle");

        server
            .handle_client_message_from_lifecycle(
                &player_id,
                ClientMessage::GameData {
                    data: serde_json::json!({"d": 1}),
                    class: Some(DeliveryClass::Latest),
                    key: None,
                },
                lifecycle,
            )
            .await;

        let response = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("refusal arrives before the deadline")
            .expect("response channel remains open");
        assert!(
            matches!(
                response.as_ref(),
                ServerMessage::Error {
                    error_code: Some(ErrorCode::InvalidDeliveryClass),
                    ..
                }
            ),
            "expected INVALID_DELIVERY_CLASS, got {response:?}"
        );
        assert_room_liveness_unchanged(
            &server,
            &player_id,
            &room_id,
            room_activity_before,
            updates_before,
            skipped_before,
            "invalid delivery class",
        )
        .await;
    }

    async fn register_and_join_liveness_client(
        server: &Arc<EnhancedGameServer>,
        port: u16,
        game_name: &str,
        room_code: &str,
        player_name: &str,
    ) -> (
        PlayerId,
        mpsc::Receiver<Arc<ServerMessage>>,
        crate::protocol::RoomId,
    ) {
        let (sender, mut receiver) = mpsc::channel(32);
        let player_id = server
            .connection_manager
            .register_client(
                sender,
                crate::coordination::ConnectionCloseSignal::detached(),
                format!("127.0.0.1:{port}").parse().unwrap(),
                server.instance_id,
            )
            .await
            .expect("client registration");
        server
            .handle_join_room(
                &player_id,
                game_name.to_string(),
                Some(room_code.to_string()),
                player_name.to_string(),
                Some(2),
                Some(false),
                None,
                None,
                None,
            )
            .await;
        loop {
            match receiver.try_recv() {
                Ok(message) if matches!(message.as_ref(), ServerMessage::RoomJoined(_)) => break,
                Ok(_) => {}
                Err(mpsc::error::TryRecvError::Empty) => {
                    panic!("join completed without a RoomJoined response")
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    panic!("join response channel closed unexpectedly")
                }
            }
        }
        drain_liveness_messages(&mut receiver);
        let room_id = server
            .get_client_room(&player_id)
            .await
            .expect("joined player has a room");
        (player_id, receiver, room_id)
    }

    fn drain_liveness_messages(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) {
        loop {
            match receiver.try_recv() {
                Ok(_) => {}
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    panic!("response channel closed while draining setup messages")
                }
            }
        }
    }

    fn liveness_server_config() -> ServerConfig {
        ServerConfig {
            heartbeat_throttle: StdDuration::ZERO,
            max_connections_per_ip: 32,
            max_message_size: 4_096,
            max_signal_bytes: 64,
            max_connection_info_bytes: 256,
            ..ServerConfig::default()
        }
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn refused_text_frames_do_not_refresh_client_or_room_liveness() {
        let server = create_test_server_with_config(ServerConfig {
            heartbeat_throttle: StdDuration::ZERO,
            max_connections_per_ip: 32,
            max_message_size: 4_096,
            max_signal_bytes: 8,
            max_connection_info_bytes: 8,
            ..ServerConfig::default()
        })
        .await;
        let (player_id, mut receiver, room_id) =
            register_room_liveness_client(&server, 45_025, "text-refusal-liveness", "TREF01").await;
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .expect("test server uses in-memory storage");
        database
            .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
            .await;
        let room_activity_before = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        advance(Duration::from_millis(25)).await;
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![player_id],
            "client should be stale before any refused frame"
        );
        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        let skipped_before = server.metrics.heartbeat_skipped.load(Ordering::Relaxed);

        let cases = [
            (
                "invalid join",
                ClientMessage::JoinRoom {
                    game_name: "   ".to_string(),
                    room_code: None,
                    player_name: "Valid".to_string(),
                    max_players: None,
                    supports_authority: None,
                    relay_transport: None,
                    password: None,
                    join_only: None,
                },
                ErrorCode::InvalidGameName,
            ),
            (
                "oversized signal",
                ClientMessage::Signal {
                    to: player_id,
                    generation: crate::protocol::SessionGeneration::nil(),
                    signal: serde_json::json!({"data": "x".repeat(64)}),
                },
                ErrorCode::SignalTooLarge,
            ),
            (
                "invalid signal target",
                ClientMessage::Signal {
                    to: PlayerId::new_v4(),
                    generation: crate::protocol::SessionGeneration::nil(),
                    signal: serde_json::json!(1),
                },
                ErrorCode::SignalTargetNotFound,
            ),
            (
                "capability-refused room operation",
                ClientMessage::RoomOperation {
                    operation_id: uuid::Uuid::from_u128(1),
                    operation: Box::new(RoomOperationRequest::LeaveRoom),
                },
                ErrorCode::InvalidInput,
            ),
            (
                "router-refused reconnect",
                ClientMessage::Reconnect {
                    player_id,
                    room_id,
                    auth_token: "token".to_string(),
                },
                ErrorCode::ReconnectionFailed,
            ),
            (
                "oversized connection info",
                ClientMessage::ProvideConnectionInfo {
                    connection_info: ConnectionInfo::WebRTC {
                        sdp: Some("x".repeat(64)),
                        ice_candidates: Vec::new(),
                    },
                },
                ErrorCode::MessageTooLarge,
            ),
        ];

        for (context, message, expected_code) in cases {
            server.handle_client_message(&player_id, message).await;
            let response = timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap_or_else(|_| panic!("{context}: refusal arrives before the deadline"))
                .unwrap_or_else(|| panic!("{context}: response channel remains open"));
            match response.as_ref() {
                ServerMessage::Error { error_code, .. }
                | ServerMessage::RoomJoinFailed { error_code, .. } => {
                    assert_eq!(
                        *error_code,
                        Some(expected_code),
                        "{context}: unexpected refusal {response:?}"
                    );
                }
                other => panic!("{context}: unexpected refusal {other:?}"),
            }
            assert_room_liveness_unchanged(
                &server,
                &player_id,
                &room_id,
                room_activity_before,
                updates_before,
                skipped_before,
                context,
            )
            .await;
        }

        // A report for a transport this connection did not negotiate is
        // refused and must not refresh liveness.
        server
            .handle_client_message(
                &player_id,
                ClientMessage::TransportStatus {
                    transport: Transport::WebRtc,
                    connected: true,
                },
            )
            .await;
        assert_room_liveness_unchanged(
            &server,
            &player_id,
            &room_id,
            room_activity_before,
            updates_before,
            skipped_before,
            "unnegotiated transport status",
        )
        .await;
        let unexpected = receiver.try_recv();
        assert!(matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)));
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn accepted_and_roomless_json_game_data_refresh_client_and_room_liveness() {
        for (index, compact) in [false, true].into_iter().enumerate() {
            let server = create_test_server_with_config(ServerConfig {
                heartbeat_throttle: StdDuration::ZERO,
                max_connections_per_ip: 32,
                max_message_size: 512,
                max_signal_bytes: 4,
                max_connection_info_bytes: 4,
                ..ServerConfig::default()
            })
            .await;
            let (player_id, mut receiver, room_id) = register_room_liveness_client(
                &server,
                45_040 + u16::try_from(index).unwrap(),
                &format!("accepted-liveness-{index}"),
                &format!("ALIV{index:02}"),
            )
            .await;
            let database = server
                .database
                .as_any()
                .downcast_ref::<InMemoryDatabase>()
                .expect("test server uses in-memory storage");
            database
                .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
                .await;
            let room_activity_before = server
                .database
                .get_room_by_id(&room_id)
                .await
                .expect("room lookup")
                .expect("room exists")
                .last_activity;
            advance(Duration::from_millis(25)).await;
            assert_eq!(
                server
                    .connection_manager
                    .collect_expired_clients(StdDuration::from_millis(5)),
                vec![player_id]
            );
            let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);

            if compact {
                send_compact_json_frame(&server, &player_id, "{\"d\":1}").await;
            } else {
                server
                    .handle_client_message(
                        &player_id,
                        ClientMessage::GameData {
                            data: serde_json::json!({"d": 1}),
                            class: None,
                            key: None,
                        },
                    )
                    .await;
            }

            assert_eq!(
                server.metrics.heartbeat_updates.load(Ordering::Relaxed),
                updates_before + 1,
                "compact={compact}: accepted frame refreshes last_seen"
            );
            assert!(
                server
                    .connection_manager
                    .collect_expired_clients(StdDuration::from_millis(5))
                    .is_empty(),
                "compact={compact}: accepted frame refreshes client activity"
            );
            let room_activity_after = server
                .database
                .get_room_by_id(&room_id)
                .await
                .expect("room lookup")
                .expect("room exists")
                .last_activity;
            assert!(
                room_activity_after > room_activity_before,
                "compact={compact}: accepted frame refreshes room activity"
            );
            let unexpected = receiver.try_recv();
            assert!(
                matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)),
                "compact={compact}: accepted frame sends no error"
            );
        }

        let server = create_test_server_with_config(ServerConfig {
            heartbeat_throttle: StdDuration::ZERO,
            max_connections_per_ip: 32,
            max_message_size: 512,
            max_signal_bytes: 4,
            max_connection_info_bytes: 4,
            ..ServerConfig::default()
        })
        .await;
        let (sender, mut receiver) = mpsc::channel(4);
        let roomless = server
            .connection_manager
            .register_client(
                sender,
                crate::coordination::ConnectionCloseSignal::detached(),
                "127.0.0.1:45050".parse().unwrap(),
                server.instance_id,
            )
            .await
            .expect("client registration");
        negotiate_v3_compact(&server, &roomless);
        advance(Duration::from_millis(25)).await;
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![roomless]
        );
        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);

        server
            .handle_client_message(
                &roomless,
                ClientMessage::GameData {
                    data: serde_json::json!({"d": 1}),
                    class: None,
                    key: None,
                },
            )
            .await;

        let response = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("roomless refusal arrives before the deadline")
            .expect("response channel remains open");
        assert!(
            matches!(
                response.as_ref(),
                ServerMessage::Error {
                    error_code: Some(ErrorCode::NotInRoom),
                    ..
                }
            ),
            "expected NOT_IN_ROOM, got {response:?}"
        );
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            updates_before + 1,
            "valid roomless frame keeps its liveness refresh"
        );
        assert!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5))
                .is_empty(),
            "valid roomless frame refreshes client activity"
        );
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn accepted_text_frames_refresh_client_and_room_liveness() {
        let server = create_test_server_with_config(liveness_server_config()).await;
        let (sender, mut receiver) = mpsc::channel(16);
        let join_player = server
            .connection_manager
            .register_client(
                sender,
                crate::coordination::ConnectionCloseSignal::detached(),
                "127.0.0.1:45060".parse().unwrap(),
                server.instance_id,
            )
            .await
            .expect("client registration");
        advance(Duration::from_millis(25)).await;
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![join_player]
        );
        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        server
            .handle_client_message(
                &join_player,
                ClientMessage::JoinRoom {
                    game_name: "accepted-join-liveness".into(),
                    room_code: None,
                    player_name: "Host".into(),
                    max_players: Some(2),
                    supports_authority: Some(false),
                    relay_transport: None,
                    password: None,
                    join_only: None,
                },
            )
            .await;
        let response = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("join response arrives")
            .expect("join response channel open");
        assert!(matches!(response.as_ref(), ServerMessage::RoomJoined(_)));
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            updates_before + 1,
            "accepted JoinRoom refreshes last_seen"
        );
        assert!(server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5))
            .is_empty());

        // Seated accepted frames refresh client and room liveness.
        for (index, case) in [
            "player-ready",
            "provide-info",
            "room-operation-leave",
            "transport-status",
        ]
        .into_iter()
        .enumerate()
        {
            let server = create_test_server_with_config(liveness_server_config()).await;
            let (player, mut receiver, room_id) = register_and_join_liveness_client(
                &server,
                45_061 + u16::try_from(index).unwrap(),
                case,
                "ACPT01",
                "Host",
            )
            .await;
            if case == "room-operation-leave" {
                negotiate_v3_compact(&server, &player);
                server.set_client_room_operation_ids(&player, true);
            } else if case == "transport-status" {
                server.set_client_protocol(
                    &player,
                    NegotiatedProtocol {
                        version: 3,
                        transports: vec![Transport::Relay, Transport::WebRtc],
                        topologies: vec![Topology::Relay, Topology::Mesh],
                    },
                );
            }
            let database = server
                .database
                .as_any()
                .downcast_ref::<InMemoryDatabase>()
                .expect("test server uses in-memory storage");
            database
                .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
                .await;
            let room_activity_before = server
                .database
                .get_room_by_id(&room_id)
                .await
                .expect("room lookup")
                .expect("room exists")
                .last_activity;
            advance(Duration::from_millis(25)).await;
            assert_eq!(
                server
                    .connection_manager
                    .collect_expired_clients(StdDuration::from_millis(5)),
                vec![player],
                "{case}: client should be stale before the accepted frame"
            );
            let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
            let response = match case {
                "player-ready" => {
                    server
                        .handle_client_message(&player, ClientMessage::PlayerReady)
                        .await;
                    Some(
                        timeout(Duration::from_secs(1), receiver.recv())
                            .await
                            .expect("ready reply arrives")
                            .expect("ready reply channel open"),
                    )
                }
                "provide-info" => {
                    server
                        .handle_client_message(
                            &player,
                            ClientMessage::ProvideConnectionInfo {
                                connection_info: ConnectionInfo::Direct {
                                    host: "127.0.0.1".to_string(),
                                    port: 7_777,
                                },
                            },
                        )
                        .await;
                    let unexpected = receiver.try_recv();
                    assert!(matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)));
                    None
                }
                "room-operation-leave" => {
                    server
                        .handle_client_message(
                            &player,
                            ClientMessage::RoomOperation {
                                operation_id: uuid::Uuid::from_u128(7),
                                operation: Box::new(RoomOperationRequest::LeaveRoom),
                            },
                        )
                        .await;
                    Some(
                        timeout(Duration::from_secs(1), receiver.recv())
                            .await
                            .expect("leave result arrives")
                            .expect("leave result channel open"),
                    )
                }
                "transport-status" => {
                    server
                        .handle_client_message(
                            &player,
                            ClientMessage::TransportStatus {
                                transport: Transport::WebRtc,
                                connected: true,
                            },
                        )
                        .await;
                    let unexpected = receiver.try_recv();
                    assert!(matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)));
                    None
                }
                _ => unreachable!(),
            };
            if let Some(response) = response {
                match case {
                    "player-ready" => assert!(matches!(
                        response.as_ref(),
                        ServerMessage::LobbyStateChanged { .. }
                    )),
                    "room-operation-leave" => assert!(matches!(
                        response.as_ref(),
                        ServerMessage::RoomOperationResult { result, .. }
                            if matches!(result.as_ref(), crate::protocol::RoomOperationResult::RoomLeft)
                    )),
                    _ => unreachable!(),
                }
            }
            assert_eq!(
                server.metrics.heartbeat_updates.load(Ordering::Relaxed),
                updates_before + 1,
                "{case}: accepted frame refreshes last_seen"
            );
            assert!(
                server
                    .connection_manager
                    .collect_expired_clients(StdDuration::from_millis(5))
                    .is_empty(),
                "{case}: accepted frame refreshes client activity"
            );
            let room_activity_after = server
                .database
                .get_room_by_id(&room_id)
                .await
                .expect("room lookup")
                .expect("room exists")
                .last_activity;
            assert!(
                room_activity_after > room_activity_before,
                "{case}: accepted frame refreshes room activity"
            );
        }

        // Accepted Signal refreshes the sender and leaves the recipient to
        // refresh on its own next frame.
        let server = create_test_server_with_config(liveness_server_config()).await;
        let (sender, mut sender_receiver, room_id) = register_and_join_liveness_client(
            &server,
            45_070,
            "accepted-signal-liveness",
            "ACPT02",
            "Host",
        )
        .await;
        let (target, mut target_receiver, _) = register_and_join_liveness_client(
            &server,
            45_071,
            "accepted-signal-liveness",
            "ACPT02",
            "Guest",
        )
        .await;
        drain_liveness_messages(&mut sender_receiver);
        drain_liveness_messages(&mut target_receiver);
        let protocol = NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay, Transport::WebRtc],
            topologies: vec![Topology::Relay, Topology::Mesh],
        };
        server.set_client_protocol(&sender, protocol.clone());
        server.set_client_protocol(&target, protocol);
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .expect("test server uses in-memory storage");
        database
            .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
            .await;
        let room_activity_before = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        advance(Duration::from_millis(25)).await;
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5))
                .len(),
            2
        );
        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        server
            .handle_client_message(
                &sender,
                ClientMessage::Signal {
                    to: target,
                    generation: crate::protocol::SessionGeneration::nil(),
                    signal: serde_json::json!({"Offer": "v"}),
                },
            )
            .await;
        let delivered = timeout(Duration::from_secs(1), target_receiver.recv())
            .await
            .expect("signal arrives")
            .expect("signal channel open");
        assert!(matches!(delivered.as_ref(), ServerMessage::Signal { .. }));
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            updates_before + 1,
            "accepted Signal refreshes last_seen"
        );
        let expired = server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5));
        assert!(
            !expired.contains(&sender),
            "accepted Signal refreshes sender"
        );
        let room_activity_after = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        assert!(
            room_activity_after > room_activity_before,
            "accepted Signal refreshes room activity"
        );
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn accepted_join_refreshes_before_peer_publication_waits() {
        let server = create_test_server_with_config(liveness_server_config()).await;
        let (peer_sender, mut peer_receiver) = mpsc::channel(4);
        let peer = server
            .connection_manager
            .register_client(
                peer_sender.clone(),
                crate::coordination::ConnectionCloseSignal::detached(),
                "127.0.0.1:45090".parse().unwrap(),
                server.instance_id,
            )
            .await
            .expect("peer registration");
        server
            .handle_join_room(
                &peer,
                "slow-publish-join".to_string(),
                Some("SLOW01".to_string()),
                "Peer".to_string(),
                Some(4),
                Some(false),
                None,
                None,
                None,
            )
            .await;
        drain_liveness_messages(&mut peer_receiver);
        for _ in 0..4 {
            peer_sender
                .try_send(Arc::new(ServerMessage::Pong))
                .expect("fill the peer queue");
        }
        let (joiner_sender, mut joiner_receiver) = mpsc::channel(16);
        let joiner = server
            .connection_manager
            .register_client(
                joiner_sender,
                crate::coordination::ConnectionCloseSignal::detached(),
                "127.0.0.1:45091".parse().unwrap(),
                server.instance_id,
            )
            .await
            .expect("joiner registration");
        advance(Duration::from_millis(25)).await;
        assert!(server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5))
            .contains(&joiner));
        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        let join_server = Arc::clone(&server);
        let mut join_task = tokio::spawn(async move {
            join_server
                .handle_client_message(
                    &joiner,
                    ClientMessage::JoinRoom {
                        game_name: "slow-publish-join".to_string(),
                        room_code: Some("SLOW01".to_string()),
                        player_name: "Joiner".to_string(),
                        max_players: Some(4),
                        supports_authority: Some(false),
                        relay_transport: None,
                        password: None,
                        join_only: None,
                    },
                )
                .await;
        });
        timeout(Duration::from_secs(1), async {
            while server
                .metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed)
                == 0
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("join publication reaches the full peer queue");
        assert!(
            !join_task.is_finished(),
            "join waits for the full peer queue before publication finishes"
        );
        let baseline = joiner_receiver
            .try_recv()
            .expect("RoomJoined baseline was delivered");
        assert!(matches!(baseline.as_ref(), ServerMessage::RoomJoined(_)));
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            updates_before + 1,
            "accepted join refreshes before peer publication waits"
        );
        assert!(
            !server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5))
                .contains(&joiner),
            "accepted joiner must not look inactive while publication is blocked"
        );
        drain_liveness_messages(&mut peer_receiver);
        timeout(Duration::from_secs(1), &mut join_task)
            .await
            .expect("join completes after the peer queue frees")
            .expect("join task does not panic");
        let published = timeout(Duration::from_secs(1), peer_receiver.recv())
            .await
            .expect("peer receives PlayerJoined")
            .expect("peer channel remains open");
        assert!(matches!(
            published.as_ref(),
            ServerMessage::PlayerJoined { player } if player.id == joiner
        ));
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn ping_with_exhausted_reply_budget_still_refreshes_liveness() {
        let server = create_test_server_with_config(ServerConfig {
            rate_limit_config: crate::rate_limit::RateLimitConfig {
                max_inbound_error_replies: 1,
                ..crate::rate_limit::RateLimitConfig::default()
            },
            ..liveness_server_config()
        })
        .await;
        let (player, mut receiver, room_id) = register_and_join_liveness_client(
            &server,
            45_080,
            "ping-budget-liveness",
            "PING01",
            "Host",
        )
        .await;
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .expect("test server uses in-memory storage");
        database
            .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
            .await;
        advance(Duration::from_millis(25)).await;
        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        server
            .handle_client_message(&player, ClientMessage::Ping)
            .await;
        let pong = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("first Pong arrives")
            .expect("response channel open");
        assert!(matches!(pong.as_ref(), ServerMessage::Pong));
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            updates_before + 1
        );

        database
            .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(5))
            .await;
        let room_activity_before = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        advance(Duration::from_millis(25)).await;
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![player]
        );
        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        server
            .handle_client_message(&player, ClientMessage::Ping)
            .await;
        let close = server
            .connection_manager
            .close_signal_for(&player)
            .expect("client close signal");
        assert_eq!(
            close.requested_reason(),
            Some(crate::coordination::CloseReason::InboundRateLimited)
        );
        assert_eq!(
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            updates_before + 1,
            "a valid Ping with an exhausted reply budget still refreshes last_seen"
        );
        assert!(server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5))
            .is_empty());
        let room_activity_after = server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .last_activity;
        assert!(room_activity_after > room_activity_before);
        let farewell = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("budget-exhaustion farewell arrives")
            .expect("response channel remains open");
        assert!(
            matches!(
                farewell.as_ref(),
                ServerMessage::Error {
                    error_code: Some(ErrorCode::RateLimitExceeded),
                    ..
                }
            ),
            "expected RATE_LIMIT_EXCEEDED farewell, got {farewell:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn zero_throttle_still_suppresses_unknown_player_last_seen() {
        let server = create_test_server_with_config(ServerConfig {
            heartbeat_throttle: StdDuration::ZERO,
            max_connections_per_ip: 32,
            ..ServerConfig::default()
        })
        .await;
        let unknown_player_id = crate::protocol::PlayerId::new_v4();

        let updates_before = server.metrics.heartbeat_updates.load(Ordering::Relaxed);
        server.maybe_update_last_seen(&unknown_player_id).await;

        assert_eq!(
            updates_before,
            server.metrics.heartbeat_updates.load(Ordering::Relaxed),
            "a teardown-racing frame from an unregistered player must not fire the heartbeat update even with the throttle disabled"
        );
        assert_eq!(
            1,
            server.metrics.heartbeat_skipped.load(Ordering::Relaxed),
            "the suppressed update must count as skipped"
        );
    }

    // Deterministic under the paused-clock runtime: the activity reaper reads
    // `tokio::time::Instant`, so `advance(..)` drives `last_ping` staleness with
    // no wall-clock dependence (no `sleep`, so nothing to overshoot under load).
    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn handle_ping_resets_timeout_and_replies() {
        let server = create_test_server().await;
        let (sender, mut receiver) = mpsc::channel(4);
        let addr: SocketAddr = "127.0.0.1:45000".parse().unwrap();

        let player_id = server
            .connection_manager
            .register_client(
                sender,
                crate::coordination::ConnectionCloseSignal::detached(),
                addr,
                server.instance_id,
            )
            .await
            .expect("client registration");

        advance(Duration::from_millis(25)).await;
        let expired_before = server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5));
        assert_eq!(
            expired_before,
            vec![player_id],
            "player should look expired before ping"
        );

        server.handle_ping(&player_id).await;

        let msg = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("channel still open")
            .expect("message present");
        assert!(
            matches!(*msg, ServerMessage::Pong),
            "server responds with Pong"
        );

        let expired_after = server
            .connection_manager
            .collect_expired_clients(StdDuration::from_millis(5));
        assert!(
            expired_after.is_empty(),
            "ping refresh should remove player from expired set"
        );
    }

    #[tokio::test(start_paused = true)]
    #[cfg(all(signal_fish_repository_tests, not(miri)))]
    async fn routed_ping_releases_reply_route_wait_on_close() {
        check_routed_ping_with_held_route(true).await;
    }

    #[tokio::test(start_paused = true)]
    #[cfg(all(signal_fish_repository_tests, not(miri)))]
    async fn routed_ping_replies_once_when_route_reopens() {
        check_routed_ping_with_held_route(false).await;
    }

    #[cfg(all(signal_fish_repository_tests, not(miri)))]
    async fn check_routed_ping_with_held_route(close_while_waiting: bool) {
        use crate::coordination::CloseReason;
        use crate::server::{InMemoryDistributedLock, InMemoryMessageCoordinator};

        let coordinator = Arc::new(InMemoryMessageCoordinator::new());
        let server =
            super::super::room_service_tests::create_test_server_with_message_coordinator_and_lock(
                ServerConfig::default(),
                coordinator.clone(),
                Arc::new(InMemoryDistributedLock::new()),
                Arc::new(InMemoryDatabase::new()),
            )
            .await;
        let player = uuid::Uuid::new_v4();
        let (sender, mut receiver) = mpsc::channel(4);
        server.connect_client(player, sender).await;
        let lifecycle = server.client_lifecycle(&player).expect("source lifecycle");
        let route = coordinator.local_clients.write().await;
        let ping = server.handle_client_message_from_lifecycle(
            &player,
            ClientMessage::Ping,
            lifecycle.clone(),
        );
        tokio::pin!(ping);
        assert!(futures_util::poll!(&mut ping).is_pending());
        assert!(
            timeout(Duration::from_millis(10), lifecycle.lock())
                .await
                .is_err(),
            "the Pong route wait must hold the source lifecycle"
        );

        if close_while_waiting {
            assert!(server
                .connection_manager
                .request_close_for(&player, CloseReason::Unregistered));
            timeout(Duration::from_millis(10), &mut ping)
                .await
                .expect("close must release the Pong route wait");
            drop(
                timeout(Duration::from_millis(10), lifecycle.lock())
                    .await
                    .expect("close must release the source lifecycle before routing resumes"),
            );
            drop(route);
        } else {
            drop(route);
            timeout(Duration::from_millis(10), &mut ping)
                .await
                .expect("live Ping must finish after routing resumes");
            let response = receiver.try_recv().expect("one Pong");
            assert!(matches!(response.as_ref(), ServerMessage::Pong));
        }
        let pending = receiver.try_recv();
        assert!(matches!(pending, Err(mpsc::error::TryRecvError::Empty)));
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn transport_pong_resets_timeout_without_application_pong() {
        let server = create_test_server().await;
        let (sender, mut receiver) = mpsc::channel(4);
        let addr: SocketAddr = "127.0.0.1:45001".parse().unwrap();
        let player_id = server
            .connection_manager
            .register_client(
                sender,
                crate::coordination::ConnectionCloseSignal::detached(),
                addr,
                server.instance_id,
            )
            .await
            .expect("client registration");

        advance(Duration::from_millis(25)).await;
        assert_eq!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5)),
            vec![player_id],
            "player should look expired before transport Pong"
        );

        server.refresh_client_activity(&player_id).await;

        assert!(
            server
                .connection_manager
                .collect_expired_clients(StdDuration::from_millis(5))
                .is_empty(),
            "transport Pong must refresh activity-reaper state"
        );
        match receiver.try_recv() {
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                panic!("transport activity test channel disconnected unexpectedly")
            }
            Ok(message) => {
                panic!("transport Pong must not generate an application response, got {message:?}")
            }
        }
    }

    #[tokio::test]
    async fn test_spectator_activity_routes_refresh_room_through_throttle_issue_241() {
        #[derive(Clone, Copy, Debug)]
        enum ActivityRoute {
            Text,
            Binary,
            ApplicationPing,
            TransportPong,
        }

        for (index, route) in [
            ActivityRoute::Text,
            ActivityRoute::Binary,
            ActivityRoute::ApplicationPing,
            ActivityRoute::TransportPong,
        ]
        .into_iter()
        .enumerate()
        {
            let server = EnhancedGameServer::new(
                ServerConfig {
                    heartbeat_throttle: StdDuration::from_secs(60),
                    max_connections_per_ip: 32,
                    ..ServerConfig::default()
                },
                ProtocolConfig::default(),
                RelayTypeConfig::default(),
                SessionConfig::default(),
                TurnConfig::default(),
                DatabaseConfig::InMemory,
                MetricsConfig::default(),
                CoordinationConfig::default(),
                TransportSecurityConfig::default(),
                Vec::new(),
            )
            .await
            .expect("failed to construct test server");
            let creator_id = crate::protocol::PlayerId::new_v4();
            let room = server
                .database
                .create_room(
                    format!("spectator-heartbeat-{index}"),
                    Some(format!("SPH{index:03}")),
                    2,
                    true,
                    creator_id,
                    "relay".to_string(),
                    "us-east-1".to_string(),
                    None,
                )
                .await
                .expect("create spectator room");
            let (sender, _receiver) = mpsc::channel(8);
            let spectator_id = server
                .connection_manager
                .register_client(
                    sender,
                    crate::coordination::ConnectionCloseSignal::detached(),
                    format!("127.0.0.1:{}", 45_100 + index)
                        .parse()
                        .expect("test address"),
                    server.instance_id,
                )
                .await
                .expect("client registration");
            server
                .spectator_service
                .join(
                    &spectator_id,
                    room.game_name.clone(),
                    room.code.clone(),
                    "Watcher".to_string(),
                )
                .await
                .expect("spectator joins");
            let before = server
                .database
                .get_room_by_id(&room.id)
                .await
                .expect("room lookup")
                .expect("room exists")
                .last_activity;

            tokio::time::sleep(Duration::from_millis(2)).await;
            match route {
                ActivityRoute::Text => {
                    // A valid roomless text frame keeps its pinned liveness
                    // contract; refused PlayerReady no longer refreshes (#2177).
                    server
                        .handle_client_message(
                            &spectator_id,
                            ClientMessage::GameData {
                                data: serde_json::json!({"d": 1}),
                                class: None,
                                key: None,
                            },
                        )
                        .await;
                }
                ActivityRoute::Binary => {
                    server
                        .handle_game_data_binary(
                            &spectator_id,
                            GameDataEncoding::MessagePack,
                            Bytes::from_static(b"binary-liveness"),
                        )
                        .await;
                }
                ActivityRoute::ApplicationPing => {
                    server
                        .handle_client_message(&spectator_id, ClientMessage::Ping)
                        .await;
                }
                ActivityRoute::TransportPong => {
                    server.refresh_client_activity(&spectator_id).await;
                }
            }

            let after = server
                .database
                .get_room_by_id(&room.id)
                .await
                .expect("room lookup")
                .expect("room exists")
                .last_activity;
            assert!(
                after > before,
                "{route:?} must refresh spectator room activity"
            );

            server.refresh_client_activity(&spectator_id).await;
            let throttled = server
                .database
                .get_room_by_id(&room.id)
                .await
                .expect("room lookup")
                .expect("room exists")
                .last_activity;
            assert_eq!(
                throttled, after,
                "{route:?} must establish the nonzero throttle baseline"
            );
        }
    }

    #[tokio::test]
    async fn test_spectator_only_active_traffic_survives_inactive_gc_issue_241() {
        let server = EnhancedGameServer::new(
            ServerConfig {
                heartbeat_throttle: StdDuration::ZERO,
                max_connections_per_ip: 32,
                ..ServerConfig::default()
            },
            ProtocolConfig::default(),
            RelayTypeConfig::default(),
            SessionConfig::default(),
            TurnConfig::default(),
            DatabaseConfig::InMemory,
            MetricsConfig::default(),
            CoordinationConfig::default(),
            TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await
        .expect("failed to construct test server");

        let mut room_ids = Vec::new();
        let mut spectator_ids = Vec::new();
        for index in 0..2 {
            let creator_id = crate::protocol::PlayerId::new_v4();
            let room = server
                .database
                .create_room(
                    format!("spectator-only-gc-{index}"),
                    Some(format!("SGC{index:03}")),
                    2,
                    true,
                    creator_id,
                    "relay".to_string(),
                    "us-east-1".to_string(),
                    None,
                )
                .await
                .expect("create spectator-only room");
            let (sender, _receiver) = mpsc::channel(8);
            let spectator_id = server
                .connection_manager
                .register_client(
                    sender,
                    crate::coordination::ConnectionCloseSignal::detached(),
                    format!("127.0.0.1:{}", 45_200 + index)
                        .parse()
                        .expect("test address"),
                    server.instance_id,
                )
                .await
                .expect("client registration");
            server
                .spectator_service
                .join(
                    &spectator_id,
                    room.game_name.clone(),
                    room.code.clone(),
                    "Watcher".to_string(),
                )
                .await
                .expect("spectator joins");
            server
                .database
                .remove_player_from_room(&room.id, &creator_id)
                .await
                .expect("creator removal succeeds");
            room_ids.push(room.id);
            spectator_ids.push(spectator_id);
        }

        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .expect("test server uses the in-memory database");
        for room_id in &room_ids {
            database
                .backdate_room_activity_for_test(room_id, jiff::SignedDuration::from_hours(2))
                .await;
        }

        server
            .handle_client_message(&spectator_ids[0], ClientMessage::Ping)
            .await;

        let outcome = server
            .database
            .cleanup_expired_rooms(
                jiff::SignedDuration::ZERO,
                jiff::SignedDuration::from_hours(1),
                &HashSet::new(),
            )
            .await
            .expect("inactive cleanup succeeds");

        assert_eq!(outcome.inactive_rooms_cleaned, 1);
        assert!(server
            .database
            .get_room_by_id(&room_ids[0])
            .await
            .expect("active room lookup succeeds")
            .is_some());
        assert!(server
            .database
            .get_room_by_id(&room_ids[1])
            .await
            .expect("control room lookup succeeds")
            .is_none());
    }
}
