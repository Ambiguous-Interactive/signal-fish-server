use crate::coordination::ConnectionCloseSignal;
use crate::protocol::{PlayerId, ServerMessage};
use std::sync::Arc;

use super::{ClientLifecycle, EnhancedGameServer};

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

    /// Handle ping with coordination.
    ///
    /// Close can interrupt a pending source or reply route wait.
    /// An admitted reply retains source ordering if its caller is canceled.
    /// A live Ping records the in-memory timestamp for disconnect detection and
    /// replies `Pong`. The throttled `last_seen` + room-activity refresh is done
    /// once per inbound message by the router (`handle_client_message` →
    /// `maybe_update_last_seen`), so `Ping` needs no separate refresh here.
    ///
    /// The `Pong` reply charges the per-connection error-reply budget
    /// (issue #518): a Ping flood is the same one-write-one-reply
    /// amplification channel as malformed-frame refusals. An exhausted budget
    /// closes the connection with `4006 inbound_rate_limited` instead of
    /// answering again; liveness is still recorded for the frame that trips
    /// it, and the close itself follows.
    pub async fn handle_ping(&self, player_id: &PlayerId) {
        self.handle_ping_from_lifecycle(player_id, None).await;
    }

    pub(super) async fn handle_ping_from_lifecycle(
        &self,
        player_id: &PlayerId,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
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
        let threshold = self.config.heartbeat_throttle;

        let reservation = self
            .connection_manager
            .reserve_last_seen_update(player_id, threshold);

        if let Some(reservation) = reservation {
            self.metrics.increment_heartbeat_updates();
            let player_updated = match self.database.update_player_last_seen(player_id).await {
                Err(e) => {
                    tracing::warn!(%player_id, "Failed to update player last_seen: {}", e);
                    false
                }
                Ok(()) => true,
            };
            let occupied_room = self
                .connection_manager
                .get_client_room(player_id)
                .or_else(|| self.spectator_service.spectator_room(player_id));
            let room_updated = if let Some(room_id) = occupied_room {
                match self.database.update_room_activity(&room_id).await {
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
            self.metrics.increment_heartbeat_skipped();
            tracing::trace!(%player_id, "Skipped last_seen update (throttled)");
        }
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
        ClientMessage, DeliveryClass, ErrorCode, GameDataEncoding, PlayerId, ServerMessage,
        Topology, Transport,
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
                    server
                        .handle_client_message(&spectator_id, ClientMessage::PlayerReady)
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
