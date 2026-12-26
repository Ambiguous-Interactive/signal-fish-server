use crate::auth::AppContext;
use crate::config::AppRegistrationEntry;
use crate::coordination::{
    ClientDeliveryHandle, CloseReason, ConnectionCloseSignal, DeliveryOutcome, DeliveryPermit,
    DeliveryReserveError, DeliverySender, DeliveryTrySendError, ImmediateGameDataBroadcast,
    InMemoryRoomOperationCoordinator, MessageCoordinator, RelayEnqueueOutcome, RoomEventCompletion,
    RoomEventJob, RoomEventMutationGuard, RoomEventSequencer, RoomMessageTransactionOutcome,
    RoomRecipientMessages,
};
use crate::database::{create_database, DatabaseConfig, GameDatabase};
use crate::distributed::{DistributedLock, InMemoryDistributedLock};
use crate::metrics::{ConnectionDeliveryStats, ServerMetrics};
use crate::protocol::{
    room_codes, ErrorCode, GameDataEncoding, PlayerId, RoomId, RoomOperationId, ServerMessage,
    SpectatorStateChangeReason, Transport,
};
use crate::rate_limit::{RateLimitConfig, RoomRateLimiter};
use anyhow::Result;
use dashmap::DashMap;
#[cfg(test)]
use std::collections::VecDeque;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::AtomicUsize;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8};
use std::sync::Mutex as StdMutex;
use std::sync::{Arc, OnceLock};
use thiserror::Error;
use tokio::sync::{mpsc, watch, Notify, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio::time::Duration;
use uuid::Uuid;

fn signed_duration_from_std(duration: Duration) -> jiff::SignedDuration {
    jiff::SignedDuration::try_from(duration).unwrap_or(jiff::SignedDuration::MAX)
}

#[cfg(test)]
mod constructor_validation_tests {
    use super::{EnhancedGameServer, ServerConfig};
    use crate::config::{
        AppRegistrationEntry, CoordinationConfig, MetricsConfig, ProtocolConfig, RelayTypeConfig,
        SessionConfig, TransportSecurityConfig, TurnConfig,
    };
    use crate::database::DatabaseConfig;
    use crate::protocol::IceServer;
    use std::time::Duration;

    // Regression #836: runtime configuration is also a credential holder.
    #[test]
    fn runtime_server_config_debug_redacts_metrics_credentials() {
        let secret = "private-runtime-metrics-credential";
        let config = ServerConfig {
            metrics_auth_token: Some(secret.to_string()),
            ..ServerConfig::default()
        };
        for diagnostic in [format!("{config:?}"), format!("{config:#?}")] {
            assert!(!diagnostic.contains(secret));
            assert!(!diagnostic.contains("private-runtime"));
            assert!(diagnostic.contains("max_outbound_message_size"));
        }
        assert_eq!(config.metrics_auth_token.as_deref(), Some(secret));
    }

    #[derive(Default)]
    struct ConstructorInputs {
        server: ServerConfig,
        protocol: ProtocolConfig,
        session: SessionConfig,
        turn: TurnConfig,
        transport: TransportSecurityConfig,
        allowed_apps: Vec<AppRegistrationEntry>,
        relay_types: RelayTypeConfig,
    }

    struct InvalidConstructorCase {
        name: &'static str,
        mutate: fn(&mut ConstructorInputs),
        expected: &'static str,
    }

    #[tokio::test]
    async fn constructor_rejects_invalid_runtime_inputs_before_initialization() {
        let cases = [
            InvalidConstructorCase {
                name: "generated code exceeds inbound frame",
                mutate: |inputs| inputs.protocol.room_code_length = 65_537,
                expected: "protocol.room_code_length",
            },
            InvalidConstructorCase {
                name: "generated code exceeds exact inbound code budget",
                mutate: |inputs| inputs.protocol.room_code_length = 65_460,
                expected: "protocol.room_code_length",
            },
            InvalidConstructorCase {
                name: "generated code exceeds actual outbound metadata budget",
                mutate: |inputs| {
                    inputs.server.max_message_size = 500;
                    inputs.server.max_outbound_message_size = 756;
                    inputs.server.max_signal_bytes = 1;
                    inputs.server.max_connection_info_bytes = 1;
                    inputs.protocol.max_players_limit = 2;
                    inputs.server.default_max_players = 2;
                    inputs.protocol.room_code_length = 338;
                },
                expected: "security.max_outbound_message_size",
            },
            InvalidConstructorCase {
                name: "generated code consumes inbound envelope",
                mutate: |inputs| inputs.protocol.room_code_length = 65_536,
                expected: "protocol.room_code_length",
            },
            InvalidConstructorCase {
                name: "generated code exceeds outbound envelope budget",
                mutate: |inputs| {
                    inputs.server.max_message_size = 500;
                    inputs.server.max_outbound_message_size = 756;
                    inputs.server.max_signal_bytes = 1;
                    inputs.server.max_connection_info_bytes = 1;
                    inputs.protocol.max_players_limit = 2;
                    inputs.server.default_max_players = 2;
                    inputs.protocol.room_code_length = 400;
                },
                expected: "security.max_outbound_message_size",
            },
            InvalidConstructorCase {
                name: "impossible generated code allocation",
                mutate: |inputs| inputs.protocol.room_code_length = usize::MAX,
                expected: "protocol.room_code_length",
            },
            InvalidConstructorCase {
                name: "oversized event buffer",
                mutate: |inputs| {
                    inputs.server.event_buffer_size =
                        crate::config::server::MAX_EVENT_BUFFER_SIZE + 1;
                },
                expected: "event_buffer_size must not exceed",
            },
            InvalidConstructorCase {
                name: "zero inbound and signal caps",
                mutate: |inputs| {
                    inputs.server.max_message_size = 0;
                    inputs.server.max_signal_bytes = 0;
                },
                expected: "max_message_size must be greater than 0",
            },
            InvalidConstructorCase {
                name: "zero signal cap",
                mutate: |inputs| inputs.server.max_signal_bytes = 0,
                expected: "max_signal_bytes must be greater than 0",
            },
            InvalidConstructorCase {
                name: "zero connection-info cap",
                mutate: |inputs| inputs.server.max_connection_info_bytes = 0,
                expected: "max_connection_info_bytes must be greater than 0",
            },
            InvalidConstructorCase {
                name: "connection-info cap above the frame cap is dead config",
                mutate: |inputs| inputs.server.max_connection_info_bytes = 65_537,
                expected:
                    "max_connection_info_bytes (65537) must not exceed security.max_message_size",
            },
            InvalidConstructorCase {
                name: "connection-info cap times the roster ceiling busts the outbound cap",
                mutate: |inputs| {
                    inputs.server.max_connection_info_bytes = 65_536;
                    inputs.protocol.max_players_limit = 200;
                },
                expected: "can produce a roster payload of",
            },
            InvalidConstructorCase {
                name: "zero cleanup interval",
                mutate: |inputs| inputs.server.room_cleanup_interval = Duration::ZERO,
                expected: "room_cleanup_interval must be greater than 0 seconds",
            },
            InvalidConstructorCase {
                name: "zero rate-limit window",
                mutate: |inputs| inputs.server.rate_limit_config.time_window = Duration::ZERO,
                expected: "time_window must be greater than 0 seconds",
            },
            InvalidConstructorCase {
                name: "sub-second reconnection window truncates to zero",
                mutate: |inputs| {
                    inputs.server.reconnection_window = Duration::from_millis(999);
                },
                expected: "reconnection_window must be at least 1 second",
            },
            InvalidConstructorCase {
                name: "zero connection cap",
                mutate: |inputs| inputs.server.max_connections_per_ip = 0,
                expected: "max_connections_per_ip must be greater than 0",
            },
            InvalidConstructorCase {
                name: "zero room cap",
                mutate: |inputs| inputs.server.max_rooms_per_game = 0,
                expected: "max_rooms_per_game must be greater than 0",
            },
            InvalidConstructorCase {
                name: "zero server-wide room cap",
                mutate: |inputs| inputs.server.max_rooms = 0,
                expected: "max_rooms must be greater than 0",
            },
            InvalidConstructorCase {
                name: "zero game-name cap",
                mutate: |inputs| inputs.protocol.max_game_name_length = 0,
                expected: "max_game_name_length must be greater than 0",
            },
            InvalidConstructorCase {
                name: "zero player-name cap",
                mutate: |inputs| inputs.protocol.max_player_name_length = 0,
                expected: "max_player_name_length must be greater than 0",
            },
            InvalidConstructorCase {
                name: "zero player-count ceiling",
                mutate: |inputs| inputs.protocol.max_players_limit = 0,
                expected: "max_players_limit must be greater than 0",
            },
            InvalidConstructorCase {
                name: "zero default room capacity",
                mutate: |inputs| inputs.server.default_max_players = 0,
                expected: "default_max_players must be greater than 0",
            },
            InvalidConstructorCase {
                name: "default room capacity above protocol ceiling",
                mutate: |inputs| inputs.protocol.max_players_limit = 7,
                expected: "default_max_players (8) must not exceed protocol.max_players_limit (7)",
            },
            InvalidConstructorCase {
                name: "zero occupied-room timeout",
                mutate: |inputs| inputs.server.inactive_room_timeout = Duration::ZERO,
                expected: "inactive_room_timeout must be greater than 0 seconds",
            },
            InvalidConstructorCase {
                name: "heartbeat throttle reaches occupied-room timeout",
                mutate: |inputs| {
                    inputs.server.inactive_room_timeout = Duration::from_secs(30);
                    inputs.server.heartbeat_throttle = Duration::from_secs(30);
                },
                expected: "heartbeat_throttle",
            },
            InvalidConstructorCase {
                name: "unbounded batching deadline",
                mutate: |inputs| {
                    inputs.server.websocket_config.enable_batching = true;
                    inputs.server.websocket_config.batch_interval_ms = 60_001;
                },
                expected: "batch_interval_ms must not exceed",
            },
            InvalidConstructorCase {
                name: "zero reliable sojourn bound",
                mutate: |inputs| inputs.server.websocket_config.max_sojourn_ms = 0,
                expected: "max_sojourn_ms must be greater than 0",
            },
            InvalidConstructorCase {
                name: "zero Pong deadline",
                mutate: |inputs| inputs.server.websocket_config.pong_timeout_secs = 0,
                expected: "pong_timeout_secs must be greater than 0",
            },
            InvalidConstructorCase {
                name: "slow-consumer and activity timeout inversion",
                mutate: |inputs| {
                    inputs.server.ping_timeout = Duration::from_secs(30);
                    inputs.server.websocket_config.slow_consumer_timeout_ms = 30_000;
                },
                expected: "slow_consumer_timeout_ms",
            },
            InvalidConstructorCase {
                name: "malformed static ICE URL",
                mutate: |inputs| {
                    inputs.session.ice_servers = vec![IceServer {
                        urls: vec!["https://not-an-ice-server.example".to_string()],
                        username: None,
                        credential: None,
                    }];
                },
                expected: "session.ice_servers[0].urls[0]",
            },
            InvalidConstructorCase {
                name: "enabled TURN without a secret",
                mutate: |inputs| {
                    inputs.turn.enabled = true;
                    inputs.turn.urls = vec!["turn:turn.example.com:3478".to_string()];
                    inputs.turn.static_auth_secret.clear();
                },
                expected: "turn.static_auth_secret must be set",
            },
            InvalidConstructorCase {
                name: "comma-bearing token-binding alias",
                mutate: |inputs| {
                    inputs.transport.token_binding.enabled = true;
                    inputs.transport.token_binding.subprotocol = "game,binding".to_string();
                },
                expected: "token_binding.subprotocol must be a valid HTTP token",
            },
            InvalidConstructorCase {
                name: "required token binding while disabled",
                mutate: |inputs| inputs.transport.token_binding.required = true,
                expected: "token_binding.required=true requires",
            },
            InvalidConstructorCase {
                name: "blank allowlist application name",
                mutate: |inputs| {
                    inputs.allowed_apps.push(AppRegistrationEntry {
                        app_id: "game".to_string(),
                        app_name: " \t".to_string(),
                        max_rooms: None,
                        max_players_per_room: None,
                        rate_limit_per_minute: None,
                        max_relay_bytes: None,
                        require_connect_token: None,
                    });
                },
                expected: "allowed_apps[0].app_name must not be blank",
            },
            InvalidConstructorCase {
                name: "log-unsafe allowlist application id (control character)",
                mutate: |inputs| {
                    inputs.allowed_apps.push(AppRegistrationEntry {
                        app_id: "game\n".to_string(),
                        app_name: "Game".to_string(),
                        max_rooms: None,
                        max_players_per_room: None,
                        rate_limit_per_minute: None,
                        max_relay_bytes: None,
                        require_connect_token: None,
                    });
                },
                expected: "allowed_apps[0].app_id contains control characters",
            },
            InvalidConstructorCase {
                name: "log-unsafe allowlist application id (over byte limit)",
                mutate: |inputs| {
                    inputs.allowed_apps.push(AppRegistrationEntry {
                        app_id: "a".repeat(crate::auth::MAX_APP_ID_LENGTH + 1),
                        app_name: "Game".to_string(),
                        max_rooms: None,
                        max_players_per_room: None,
                        rate_limit_per_minute: None,
                        max_relay_bytes: None,
                        require_connect_token: None,
                    });
                },
                expected: "allowed_apps[0].app_id contains control characters or exceeds",
            },
            InvalidConstructorCase {
                name: "control-character relay label",
                mutate: |inputs| inputs.relay_types.default_relay_type = "matchbox\n".to_string(),
                expected: "relay.default_relay_type contains control characters",
            },
            InvalidConstructorCase {
                name: "oversized relay label",
                mutate: |inputs| {
                    inputs.relay_types.default_relay_type =
                        "a".repeat(crate::auth::MAX_APP_ID_LENGTH + 1);
                },
                expected: "relay.default_relay_type contains control characters or exceeds",
            },
        ];

        for case in cases {
            let mut inputs = ConstructorInputs::default();
            (case.mutate)(&mut inputs);
            let result = EnhancedGameServer::new(
                inputs.server,
                inputs.protocol,
                inputs.relay_types,
                inputs.session,
                inputs.turn,
                DatabaseConfig::InMemory,
                MetricsConfig::default(),
                CoordinationConfig::default(),
                inputs.transport,
                inputs.allowed_apps,
            )
            .await;

            let error = match result {
                Ok(_) => panic!("{} must fail constructor validation", case.name),
                Err(error) => error,
            };
            assert!(
                error.to_string().contains(case.expected),
                "{} returned the wrong error: {error}",
                case.name,
            );
        }
    }
}

#[cfg(test)]
mod duration_conversion_tests {
    use super::*;

    #[test]
    fn extreme_std_duration_saturates_without_panicking() {
        let converted = std::panic::catch_unwind(|| signed_duration_from_std(Duration::MAX));
        assert_eq!(converted.ok(), Some(jiff::SignedDuration::MAX));
    }
}

mod admin;
#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
mod app_admission_tests;
mod authority;
#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
mod authority_tests;
mod connection_manager;
mod dashboard_cache;
mod game_data;
#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
mod game_data_tests;
mod heartbeat;
mod maintenance;
mod maintenance_workers;
#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
mod message_coordinator_tests;
mod message_router;
#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
mod message_router_tests;
mod messaging;
mod moderation;
#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
mod moderation_tests;
mod ready_state;
#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
mod ready_state_tests;
mod reconnection_service;
mod relay_policy;
mod room_service;
#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
mod room_service_tests;
mod roster_retry;
mod session_policy;
#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
mod session_policy_tests;
mod shutdown;
mod signaling;
#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
mod signaling_tests;
mod spectator_handlers;
mod spectator_service;

use connection_manager::ConnectionManager;
pub(crate) use connection_manager::{
    ClientLifecycle, NegotiatedProtocol, OutboundQueueSample, TransportStatusUpdate,
};
pub(crate) use game_data::AddressedTarget;
pub(crate) use signaling::canonical_json_len;

/// Scrape-time live-state posture sampled when the metrics endpoint is hit:
/// the capacity campaign's live-object observables (rooms, occupants,
/// pending publications, pending reconnections, retained replay state).
/// `None` means unavailable (the backend cannot answer cheaply) and renders
/// as an explicit absence — never a fabricated zero.
#[derive(Debug, Clone, Copy, Default)]
pub struct LiveStateSample {
    pub rooms: Option<u64>,
    pub occupants: Option<u64>,
    pub pending_publications: Option<u64>,
    pub pending_reconnections: Option<u64>,
    pub replay_rooms: Option<u64>,
    pub replay_events: Option<u64>,
}

use dashboard_cache::{DashboardMetricsCache, DashboardMetricsView};
pub(crate) use shutdown::SocketTaskGuard;
pub use shutdown::{run_drain_choreography, ShutdownDrain};
use spectator_service::SpectatorService;

#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum OwnedRoomOperationPanicPoint {
    JoinBeforeTerminal = 1,
    LeaveBeforeTerminal = 2,
    ReconnectBeforeReassignment = 3,
    ReconnectAfterReassignment = 4,
    JoinAfterTerminal = 5,
    LeaveAfterTerminal = 6,
    ReconnectAfterTerminal = 7,
    LeaveJobBeforeTerminal = 8,
    LeaveJobAfterTerminal = 9,
    JoinAfterAdmission = 10,
}

/// Dev-only entry points for allocation measurements of production server paths.
#[cfg(feature = "allocation-tracking")]
#[doc(hidden)]
pub mod allocation_benchmark {
    pub use super::game_data::broadcast_game_data_with;

    /// Warm the exact connection's close-wait locks before steady-state measurements.
    pub fn warm_close_waiters_for_measurement(
        server: &super::EnhancedGameServer,
        player_id: &crate::protocol::PlayerId,
    ) -> bool {
        if let Some(close) = server.connection_manager.close_signal_for(player_id) {
            close.warm_waiters_for_measurement();
            true
        } else {
            false
        }
    }

    /// Measure one abandoned-room attempt without worker scheduler allocations.
    pub async fn cleanup_abandoned_room_for_measurement(
        server: &super::EnhancedGameServer,
        room_id: crate::protocol::RoomId,
    ) -> bool {
        server.cleanup_abandoned_room(room_id).await
    }

    /// Hold the production room-code lock across a maintenance measurement.
    pub fn room_code_lock_for_measurement(
        server: &super::EnhancedGameServer,
    ) -> std::sync::Arc<dyn crate::distributed::DistributedLock> {
        std::sync::Arc::clone(&server.distributed_lock)
    }

    /// Measure the production connection-registry discovery used by maintenance.
    pub fn maintenance_candidates_for_measurement(
        server: &super::EnhancedGameServer,
        unregister: bool,
    ) -> Vec<(crate::protocol::RoomId, crate::protocol::PlayerId)> {
        if unregister {
            server
                .connection_manager
                .pending_unregistration_candidates()
        } else {
            server.connection_manager.assigned_room_candidates()
        }
    }

    /// Prepare registry-only room assignments without storage or socket work.
    pub async fn assign_room_for_maintenance_measurement(
        server: &super::EnhancedGameServer,
        player_id: &crate::protocol::PlayerId,
        room_id: crate::protocol::RoomId,
    ) {
        server
            .connection_manager
            .assign_client_to_room(player_id, room_id)
            .await;
    }

    /// Measure the complete pending authority notice with its production storage check.
    pub async fn publish_authority_release_for_measurement(
        server: &super::EnhancedGameServer,
        room_id: crate::protocol::RoomId,
        player_id: crate::protocol::PlayerId,
    ) -> anyhow::Result<bool> {
        server
            .publish_authority_release_for_measurement(room_id, player_id)
            .await
    }

    /// Measure the production readiness projection without socket tasks.
    pub fn apply_snapshot_readiness(
        players: &mut [crate::protocol::PlayerInfo],
        ready_players: &[crate::protocol::PlayerId],
    ) {
        super::ready_state::apply_snapshot_readiness(players, ready_players);
    }

    static SPECTATOR_ALLOCATION_OBSERVER: std::sync::OnceLock<fn(&'static str)> =
        std::sync::OnceLock::new();

    /// Attach a nonallocating observer for isolated spectator admission profiles.
    pub fn install_spectator_allocation_observer(
        observer: fn(&'static str),
    ) -> Result<(), fn(&'static str)> {
        SPECTATOR_ALLOCATION_OBSERVER.set(observer)
    }

    /// Report a measurement boundary only when a dev observer is attached.
    pub(super) fn record_spectator_allocation_stage(stage: &'static str) {
        if let Some(observer) = SPECTATOR_ALLOCATION_OBSERVER.get() {
            observer(stage);
        }
    }

    /// Enable correlated room requests in embedded allocation fixtures.
    pub fn enable_room_operations_for_measurement(
        server: &super::EnhancedGameServer,
        player_id: &crate::protocol::PlayerId,
    ) {
        server.set_client_room_operation_ids(player_id, true);
    }

    /// Select WebRTC capabilities for embedded allocation fixtures without socket tasks.
    pub fn negotiate_webrtc_for_measurement(
        server: &super::EnhancedGameServer,
        player_id: &crate::protocol::PlayerId,
    ) {
        server.set_client_protocol(
            player_id,
            super::connection_manager::NegotiatedProtocol {
                version: 3,
                transports: vec![
                    crate::protocol::Transport::Relay,
                    crate::protocol::Transport::WebRtc,
                ],
                topologies: vec![
                    crate::protocol::Topology::Relay,
                    crate::protocol::Topology::Host,
                    crate::protocol::Topology::Mesh,
                ],
            },
        );
    }

    /// Select both P2P transports with optional mesh support for allocation fixtures.
    pub fn negotiate_p2p_for_measurement(
        server: &super::EnhancedGameServer,
        player_id: &crate::protocol::PlayerId,
        mesh: bool,
    ) {
        server.set_client_protocol(
            player_id,
            super::connection_manager::NegotiatedProtocol {
                version: 3,
                transports: vec![
                    crate::protocol::Transport::Relay,
                    crate::protocol::Transport::Direct,
                    crate::protocol::Transport::WebRtc,
                ],
                topologies: if mesh {
                    vec![
                        crate::protocol::Topology::Relay,
                        crate::protocol::Topology::Host,
                        crate::protocol::Topology::Mesh,
                    ]
                } else {
                    vec![
                        crate::protocol::Topology::Relay,
                        crate::protocol::Topology::Host,
                    ]
                },
            },
        );
    }

    /// Select Direct host capabilities for embedded allocation fixtures.
    pub fn negotiate_direct_for_measurement(
        server: &super::EnhancedGameServer,
        player_id: &crate::protocol::PlayerId,
    ) {
        server.set_client_protocol(
            player_id,
            super::connection_manager::NegotiatedProtocol {
                version: 3,
                transports: vec![
                    crate::protocol::Transport::Relay,
                    crate::protocol::Transport::Direct,
                ],
                topologies: vec![
                    crate::protocol::Topology::Relay,
                    crate::protocol::Topology::Host,
                ],
            },
        );
    }

    /// Remove storage and routing before measuring the departure policy hook.
    pub async fn prepare_departure_for_measurement(
        server: &super::EnhancedGameServer,
        room_id: &crate::protocol::RoomId,
        player_id: &crate::protocol::PlayerId,
    ) -> anyhow::Result<()> {
        server
            .database
            .remove_player_from_room(room_id, player_id)
            .await?;
        let delivery = server
            .connection_manager
            .clear_room_assignment(player_id)
            .ok_or_else(|| anyhow::anyhow!("measurement player is not connected"))?;
        server
            .message_coordinator
            .register_local_client(*player_id, None, delivery)
            .await?;
        Ok(())
    }

    /// Exercise the production departure hook without measuring fixture teardown.
    pub async fn session_departure_for_measurement(
        server: &super::EnhancedGameServer,
        room_id: &crate::protocol::RoomId,
        player_id: &crate::protocol::PlayerId,
    ) -> bool {
        let before = server.active_session_plan(room_id);
        server
            .handle_session_member_departure(room_id, player_id)
            .await;
        before == server.active_session_plan(room_id)
    }

    /// Build the production one- or two-phase frame batch for isolated profiles.
    pub fn publication_batch_for_measurement(
        player_id: crate::protocol::PlayerId,
        first: std::sync::Arc<crate::protocol::ServerMessage>,
        followup: Option<std::sync::Arc<crate::protocol::ServerMessage>>,
    ) -> crate::coordination::RoomRecipientMessages {
        crate::coordination::RoomRecipientMessages::with_followup(player_id, first, followup)
    }

    /// Measure the version read used by admission and reconnect attribution.
    pub fn membership_version_for_measurement(
        server: &super::EnhancedGameServer,
        player_id: &crate::protocol::PlayerId,
    ) -> u16 {
        server.client_protocol_version(player_id)
    }

    /// Measure the production seat-fill capability check.
    pub fn sticky_admission_for_measurement(
        server: &super::EnhancedGameServer,
        player_id: &crate::protocol::PlayerId,
        topology: crate::protocol::Topology,
        transport: crate::protocol::Transport,
    ) -> bool {
        server.client_supports_sticky_plan(
            player_id,
            &super::session_policy::ActiveSessionPlan {
                topology,
                transport,
                host: None,
            },
        )
    }

    /// Measure the production reconnection token path.
    pub async fn pre_issue_token_for_measurement(
        server: &super::EnhancedGameServer,
        player_id: &crate::protocol::PlayerId,
        room_id: crate::protocol::RoomId,
    ) -> Option<String> {
        server
            .pre_issue_reconnection_token_for(player_id, room_id)
            .await
    }

    /// Retain selection inputs between allocation measurements.
    pub struct HostElectionFixture {
        members: Vec<super::session_policy::SessionMember>,
        config: crate::config::SessionConfig,
    }

    impl HostElectionFixture {
        /// Build candidates with owned names, endpoints, and capabilities.
        pub fn new(member_count: u32, direct: bool) -> Self {
            use crate::protocol::{DirectEndpoint, PlayerId, Topology, Transport};
            Self {
                members: (1..=member_count)
                    .map(|index| super::session_policy::SessionMember {
                        player_id: PlayerId::from_u128(u128::from(index)),
                        player_name: format!("host-election-player-{index}"),
                        is_authority: false,
                        joined_at: jiff::Timestamp::UNIX_EPOCH,
                        direct_endpoint: Some(DirectEndpoint {
                            host: "127.0.0.1".to_string(),
                            port: 7777,
                        }),
                        capabilities: super::session_policy::SessionCapabilities::from(
                            &super::NegotiatedProtocol {
                                version: 3,
                                transports: vec![
                                    Transport::Relay,
                                    Transport::WebRtc,
                                    Transport::Direct,
                                ],
                                topologies: vec![Topology::Relay, Topology::Host, Topology::Mesh],
                            },
                        ),
                    })
                    .collect(),
                config: crate::config::SessionConfig {
                    default_topology: Topology::Host,
                    enable_webrtc: !direct,
                    enable_direct: true,
                    ..Default::default()
                },
            }
        }

        /// Run initial selection or replace a departed host, then reuse the inputs.
        pub fn elect(&mut self, replace_host: bool) -> Option<crate::protocol::PlayerId> {
            use super::session_policy::{
                choose_session_plan, membership_session_decision, ActiveSessionPlan,
            };
            use crate::protocol::{PlayerId, Topology, Transport};
            let members = std::mem::take(&mut self.members);
            let decision = if replace_host {
                membership_session_decision(
                    Some(ActiveSessionPlan {
                        topology: Topology::Host,
                        transport: if self.config.enable_webrtc {
                            Transport::WebRtc
                        } else {
                            Transport::Direct
                        },
                        host: Some(PlayerId::nil()),
                    }),
                    None,
                    members,
                )
                .decision
            } else {
                choose_session_plan("host-election", None, members, &self.config)
            };
            self.members = decision.members;
            decision.host
        }

        /// Build every host plan with the production peer projection.
        pub fn plans_for_members(&mut self) -> Vec<crate::protocol::SessionPlanPayload> {
            self.plans_for_topology(crate::protocol::Topology::Host)
        }

        /// Build every mesh plan with the production peer projection.
        pub fn mesh_plans_for_members(&mut self) -> Vec<crate::protocol::SessionPlanPayload> {
            self.plans_for_topology(crate::protocol::Topology::Mesh)
        }

        /// Reuse inputs while projecting each member on the selected topology.
        fn plans_for_topology(
            &mut self,
            topology: crate::protocol::Topology,
        ) -> Vec<crate::protocol::SessionPlanPayload> {
            use super::session_policy::SessionPlanDecision;
            use crate::protocol::{SessionGeneration, Transport};
            let decision = SessionPlanDecision {
                generation: SessionGeneration::nil(),
                topology,
                transport: if self.config.enable_webrtc {
                    Transport::WebRtc
                } else {
                    Transport::Direct
                },
                host: (topology == crate::protocol::Topology::Host)
                    .then(|| self.members.last().map(|member| member.player_id))
                    .flatten(),
                members: std::mem::take(&mut self.members),
            };
            let projection = decision.projection();
            let plans = decision
                .members
                .iter()
                .map(|member| projection.plan_for_member(member, Vec::new()))
                .collect();
            self.members = decision.members;
            plans
        }

        /// Build a host or mesh peer list using the production publication path.
        pub fn plan_for(&mut self, mesh: bool) -> crate::protocol::SessionPlanPayload {
            use super::session_policy::SessionPlanDecision;
            use crate::protocol::{PlayerId, SessionGeneration, Topology, Transport};
            for member in &mut self.members {
                if mesh {
                    member.capabilities.mesh_topology = true;
                }
            }
            let decision = SessionPlanDecision {
                generation: SessionGeneration::new_v4(),
                topology: if mesh { Topology::Mesh } else { Topology::Host },
                transport: Transport::WebRtc,
                host: (!mesh).then_some(PlayerId::from_u128(1)),
                members: std::mem::take(&mut self.members),
            };
            let plan = decision.plan_for(PlayerId::from_u128(1), Vec::new());
            self.members = decision.members;
            plan
        }
    }

    /// Prepare the production game-start publication from caller-owned snapshots.
    pub fn start_game_builder_for_measurement(
        server: &super::EnhancedGameServer,
        room: crate::protocol::RoomId,
    ) -> crate::coordination::StartGamePublicationBuilder {
        server.start_game_publisher(room).builder()
    }

    /// Publish a captured finalized baseline through the production refresh and fallback path.
    pub async fn publish_finalized_baseline_for_measurement(
        server: &std::sync::Arc<super::EnhancedGameServer>,
        room: std::sync::Arc<crate::protocol::Room>,
        joiner: crate::protocol::PlayerId,
    ) -> bool {
        let Some(player) = room.players.get(&joiner).cloned() else {
            return false;
        };
        let guard = server
            .message_coordinator
            .lock_room_event_mutation(&room.id)
            .await;
        server
            .publish_finalized_join_membership(room, joiner, player, guard)
            .await
    }

    /// Exercise the production session-member projection without publishing frames.
    pub fn session_members_for_measurement(
        server: &super::EnhancedGameServer,
        players: &[crate::protocol::PlayerInfo],
    ) -> usize {
        std::hint::black_box(server.session_members_from(players)).len()
    }

    /// Exercise the production lobby ICE path with caller-owned room state.
    pub fn pregather_for_measurement(
        server: &super::EnhancedGameServer,
        room: &crate::protocol::Room,
        player: &crate::protocol::PlayerId,
    ) -> Vec<crate::protocol::IceServer> {
        server.pregather_ice_servers(room, player)
    }

    /// Measure the production JSON game-data sizing path.
    pub fn game_data_json_len(value: &serde_json::Value) -> usize {
        super::game_data::game_data_json_len(value)
    }

    /// Measure generic canonical JSON sizing without starting a server.
    pub fn canonical_json_len<T: serde::Serialize + ?Sized>(value: &T) -> usize {
        super::signaling::canonical_json_len(value)
    }

    /// Measure effective ready/lobby membership with caller-owned rosters.
    pub fn effective_room_members(
        stored: Vec<crate::protocol::PlayerId>,
        routed: Option<Vec<crate::protocol::PlayerId>>,
    ) -> Vec<crate::protocol::PlayerId> {
        crate::coordination::room_coordinator::effective_room_members(stored, routed)
    }

    /// Resolve the production unknown-routing status recipient fallback.
    pub async fn transport_status_fallback_recipients_for_measurement(
        server: &super::EnhancedGameServer,
        player: &crate::protocol::PlayerId,
        room: &crate::protocol::RoomId,
    ) -> anyhow::Result<Vec<crate::protocol::PlayerId>> {
        server
            .transport_status_fallback_recipients(player, room)
            .await
    }

    /// Measure routed membership normalization without starting a server.
    pub fn sorted_routed_player_ids_for_measurement(
        players: Vec<crate::protocol::PlayerId>,
    ) -> Vec<crate::protocol::PlayerId> {
        super::signaling::sorted_routed_player_ids(players)
    }
}

// Removed unused imports

/// Enhanced game server with process-local coordination.
pub struct EnhancedGameServer {
    /// In-memory game state storage
    database: Arc<dyn GameDatabase>,
    /// Connection management (clients, IP accounting)
    connection_manager: Arc<ConnectionManager>,
    /// Server configuration
    config: ServerConfig,
    /// Protocol configuration for validation
    protocol_config: crate::config::ProtocolConfig,
    /// Legacy integration-label configuration; not a routing policy.
    relay_type_config: crate::config::RelayTypeConfig,
    /// Session topology/transport selection policy (protocol v3)
    session_config: Arc<crate::config::SessionConfig>,
    /// TURN / STUN ICE-server policy (protocol v3); drives `SessionPlan.ice_servers`
    turn_config: Arc<crate::config::TurnConfig>,
    /// Rate limiter for room operations
    rate_limiter: Arc<RoomRateLimiter>,
    /// Server metrics
    pub(crate) metrics: Arc<crate::metrics::ServerMetrics>,
    /// Process-local message coordinator behind a future remote-backend seam
    message_coordinator: Arc<dyn MessageCoordinator>,
    /// Process-local room operation coordinator
    room_coordinator: Arc<InMemoryRoomOperationCoordinator>,
    /// Process-local coordination lock
    distributed_lock: Arc<dyn DistributedLock>,
    /// Instance identifier
    instance_id: Uuid,
    /// Reconnection manager for player reconnection support
    reconnection_manager: Option<Arc<crate::reconnection::ReconnectionManager>>,
    /// Public app-ID allowlist and accounting-context resolver.
    pub(crate) app_id_allowlist: Arc<crate::auth::AppIdAllowlist>,
    /// Optional tenant `connect_token` verification key (issue #517).
    /// Installed from configuration by the embedding layer (`main.rs` at
    /// startup and on SIGHUP reload); empty until then, which refuses every
    /// presented token fail-closed.
    connect_token_keys: crate::security::connect_token::ConnectTokenKeyState,
    /// Server-global tenant-credential enforcement posture (issue #574):
    /// `security.connect_token.required`, installed with the key by the
    /// embedding layer. Applications without a per-app
    /// `require_connect_token` override inherit this flag; a token-less
    /// `Authenticate` for such an application is refused with
    /// `CONNECT_TOKEN_REQUIRED`.
    connect_token_required: std::sync::atomic::AtomicBool,
    /// Mapping from room IDs to owning application IDs (for relay policies)
    room_applications: Arc<DashMap<RoomId, Uuid>>,
    /// Sticky per-room session decision recorded at finalize (protocol v3):
    /// consulted by late-join/reconnect pairing and departure re-planning
    /// instead of re-running the selection ladder (see `session_policy.rs`).
    active_session_plans: Arc<DashMap<RoomId, session_policy::ActiveSessionPlan>>,
    /// Failed departure repairs retained until maintenance revalidates the room.
    pending_session_replans: DashMap<RoomId, session_policy::PendingSessionReplan>,
    /// Durable player removals that failed after the physical connection was
    /// already gone. Maintenance retries these independently of whether
    /// reconnect support is enabled.
    pending_durable_player_detaches:
        Arc<DashMap<(RoomId, PlayerId), Option<PendingApplicationClaimRollback>>>,
    /// Committed seat removals whose authority release still needs publication.
    pending_authority_releases: Arc<DashMap<RoomId, Arc<maintenance::PendingAuthorityRelease>>>,
    /// Failed creator baselines stay closed locally until room deletion succeeds.
    pending_creation_rollbacks: Arc<DashMap<RoomId, PlayerId>>,
    /// Ordered player-pair exclusion prevents crossed eviction lifecycle cycles.
    moderation_player_gates: RoutingGateRegistry,
    abandoned_room_workers: maintenance_workers::MaintenanceWorkers,
    abandoned_room_deletion_workers: maintenance_workers::MaintenanceWorkers,
    durable_detach_workers: maintenance_workers::MaintenanceWorkers,
    expired_reconnect_workers: maintenance_workers::MaintenanceWorkers,
    session_repair_workers: maintenance_workers::MaintenanceWorkers,
    missing_room_workers: maintenance_workers::MaintenanceWorkers,
    unregister_workers: maintenance_workers::MaintenanceWorkers,
    #[cfg(test)]
    fail_retain_room_publication_snapshot: AtomicBool,
    #[cfg(test)]
    reconnect_teardown_test_gate: StdMutex<Option<Arc<ReconnectTeardownTestGate>>>,
    #[cfg(test)]
    missing_lifecycle_leave_test_gate: StdMutex<Option<Arc<MissingLifecycleLeaveTestGate>>>,
    #[cfg(test)]
    moderation_eviction_test_gate: StdMutex<Option<Arc<ModerationEvictionTestGate>>>,
    #[cfg(test)]
    moderation_lifecycle_test_gate: StdMutex<Option<Arc<ModerationLifecycleTestGate>>>,
    #[cfg(all(test, signal_fish_repository_tests))]
    shutdown_drain_attempt_tx: StdMutex<Option<std::sync::mpsc::Sender<()>>>,
    #[cfg(test)]
    scripted_room_codes: StdMutex<VecDeque<String>>,
    #[cfg(test)]
    owned_room_operation_panic: Arc<AtomicU8>,
    /// Test-only one-shot panic at the top of the owned reconnect
    /// transaction's in-task unwind supervisor. The supervisor body is itself
    /// `catch_unwind`-guarded, so this exercises the supervisor-panic
    /// fallback (direct claim release) rather than the outer `JoinError` arm.
    #[cfg(test)]
    owned_room_supervisor_panic: Arc<AtomicBool>,
    /// Test-only coordination-lock lease TTL in milliseconds. `0` keeps the
    /// production constants (`ROOM_JOIN_LOCK_TTL` and siblings). The #550
    /// stalled-lease pins shrink the lease so the renewal probe outlasts one
    /// raw TTL in milliseconds instead of real-sleeping past the production
    /// 10 s TTL — the real sleep red-waved the weekly mutation baseline
    /// against the mutants profile's 10 s hang budget (issue #604).
    #[cfg(test)]
    coordination_lock_ttl_override_ms: AtomicU64,
    /// Spectator lifecycle manager
    spectator_service: SpectatorService,
    /// Transport-level security options (TLS, token binding, etc.)
    transport_security: crate::config::TransportSecurityConfig,
    /// Cached metrics used by the admin dashboard
    dashboard_metrics_cache: Arc<DashboardMetricsCache>,
    /// Shared drain state with the advisory timestamp and local close deadline.
    shutdown_drain_timing: Arc<OnceLock<shutdown::ShutdownDrainTiming>>,
    /// The runtimes for the larger rooms, if the server has them (#2021).
    #[cfg(all(feature = "core-runtimes", unix))]
    core_runtimes: OnceLock<Arc<crate::websocket::CoreRuntimes>>,
    /// Serializes drain-gated initial baseline commits with the drain transition.
    shutdown_drain_commit_gate: Arc<StdMutex<()>>,
    /// Wakes drain-sensitive delivery paths so they can cancel backpressured
    /// normal traffic before it is enqueued after drain begins.
    shutdown_drain_tx: watch::Sender<bool>,
    /// Rate-limits unauthorized-metrics-access warnings so anonymous request
    /// loops cannot amplify operator log volume (issue #407).
    metrics_rejection_log: crate::websocket::RejectionLogThrottle,
    /// Rate-limits metrics-response truncation warnings so a persistently
    /// oversized snapshot or game-name map cannot log per dashboard poll
    /// (issue #518). One quiet period is shared across truncation sites by
    /// design: events are rare, the response markers carry the details, and
    /// each site logs a distinct reason string.
    metrics_truncation_log: crate::websocket::RejectionLogThrottle,
    /// Rate-limits rejected-upgrade warnings per source so anonymous request
    /// loops cannot amplify operator log volume (issue #411).
    upgrade_rejection_log: crate::websocket::UpgradeRejectionLogThrottle,
    /// Active real WebSocket handlers. During shutdown these stay registered
    /// until both socket halves have completed their bounded close path.
    active_socket_tasks: AtomicUsize,
    active_socket_tasks_notify: Notify,
}

#[derive(Clone, Debug)]
struct PendingApplicationClaimRollback {
    application_id: Uuid,
}

/// Test-only synchronization point for the narrow interval after a reconnect
/// record is armed but before the old connection is removed. Production has no
/// hook or branch at this boundary; `cfg(test)` keeps the deterministic H6 race
/// harness out of release builds.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct ReconnectTeardownTestGate {
    armed: Notify,
    release: Notify,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct MissingLifecycleLeaveTestGate {
    checked: Notify,
    release: Notify,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct ModerationEvictionTestGate {
    resolved: Notify,
    release_resolved: Notify,
    routed: Notify,
    release_routed: Notify,
}

#[cfg(test)]
pub(crate) struct ModerationLifecycleTestGate {
    acquired: Notify,
    acquired_count: AtomicUsize,
    release: tokio::sync::Semaphore,
}

#[cfg(test)]
impl Default for ModerationLifecycleTestGate {
    fn default() -> Self {
        Self {
            acquired: Notify::new(),
            acquired_count: AtomicUsize::new(0),
            release: tokio::sync::Semaphore::new(0),
        }
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
impl ModerationLifecycleTestGate {
    pub(crate) async fn wait_until_acquired(&self, expected: usize) {
        loop {
            let notified = self.acquired.notified();
            if self
                .acquired_count
                .load(std::sync::atomic::Ordering::SeqCst)
                >= expected
            {
                return;
            }
            notified.await;
        }
    }

    pub(crate) fn release_one(&self) {
        self.release.add_permits(1);
    }
}

#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
impl ModerationEvictionTestGate {
    pub(crate) async fn wait_until_resolved(&self) {
        self.resolved.notified().await;
    }

    pub(crate) fn release_resolved(&self) {
        self.release_resolved.notify_one();
    }

    pub(crate) async fn wait_until_routed(&self) {
        self.routed.notified().await;
    }

    pub(crate) fn release_routed(&self) {
        self.release_routed.notify_one();
    }
}

#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
impl ReconnectTeardownTestGate {
    pub(crate) async fn wait_until_armed(&self) {
        self.armed.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_one();
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
impl MissingLifecycleLeaveTestGate {
    pub(crate) async fn wait_until_checked(&self) {
        self.checked.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_one();
    }
}

#[derive(Debug, Error)]
pub enum RegisterClientError {
    #[error("Too many connections from your IP ({current}/{limit})")]
    IpLimitExceeded { current: usize, limit: usize },
    #[error("Server is at capacity ({current}/{limit} connections)")]
    CapacityExceeded { current: usize, limit: usize },
    #[error("Server is draining for shutdown")]
    ServerDraining,
    /// Admission failed before the connection identity reached its caller.
    #[error("Connection admission failed")]
    AdmissionFailed,
}

#[derive(Debug, Error)]
#[error("Game `{game_name}` already has {current} rooms (limit {limit})")]
pub struct MaxRoomsPerGameExceededError {
    pub game_name: String,
    pub current: usize,
    pub limit: usize,
}

#[derive(Debug, Error)]
#[error("Server already has {current} rooms (limit {limit})")]
pub struct MaxRoomsExceededError {
    pub current: usize,
    pub limit: usize,
}

#[derive(Debug, Error)]
#[error("Application already has {current} rooms (limit {limit})")]
pub struct MaxRoomsPerApplicationExceededError {
    pub current: usize,
    pub limit: usize,
}

#[derive(Debug, Error)]
#[error("Requested room capacity {requested} exceeds the application limit {limit}")]
pub struct MaxPlayersPerApplicationExceededError {
    pub requested: u8,
    pub limit: u8,
}

#[derive(Clone)]
pub struct ServerConfig {
    pub default_max_players: u8,
    pub ping_timeout: Duration,
    pub room_cleanup_interval: Duration,
    pub drain_grace: Duration,
    pub max_rooms_per_game: usize,
    /// Server-wide live-room ceiling across every game name. Mirrors
    /// validated `server.max_rooms` and must be greater than 0 for direct
    /// library construction (a zero cap rejects every room creation).
    pub max_rooms: usize,
    pub rate_limit_config: RateLimitConfig,
    pub empty_room_timeout: Duration,
    pub inactive_room_timeout: Duration,
    pub max_message_size: usize,
    /// Maximum encoded application payload for one outbound WebSocket
    /// message. Mirrors validated `security.max_outbound_message_size` and
    /// must be in `1..=67108864` for direct library construction.
    pub max_outbound_message_size: usize,
    /// Maximum serialized size in bytes of a v3 `Signal` payload (the opaque
    /// `signal` JSON value). Mirrors `security.max_signal_bytes`.
    pub max_signal_bytes: usize,
    /// Maximum serialized size in bytes of one self-declared peer-metadata
    /// entry (`ProvideConnectionInfo`, canonical JSON). Mirrors
    /// `security.max_connection_info_bytes` and is validated against
    /// `max_message_size` and the roster aggregate for direct library
    /// construction too.
    pub max_connection_info_bytes: usize,
    /// Optional per-encoding game-data payload ceilings (issue #634).
    /// Mirrors validated `security.max_game_data_bytes`: every configured cap
    /// is greater than 0 and does not exceed `max_message_size`. `None` keeps
    /// the frame cap for every encoding.
    pub max_game_data_bytes: Option<crate::config::GameDataBytesLimits>,
    pub max_connections_per_ip: usize,
    /// Server-wide concurrent-connection ceiling. Mirrors validated
    /// `security.max_connections` and must be greater than 0 for direct
    /// library construction (a zero cap rejects every registration).
    pub max_connections: usize,
    pub require_metrics_auth: bool,
    pub metrics_auth_token: Option<String>,
    pub reconnection_window: Duration,
    pub event_buffer_size: usize,
    pub enable_reconnection: bool,
    pub websocket_config: crate::config::WebSocketConfig,
    pub app_id_allowlist_enabled: bool,
    /// Threshold for heartbeat update throttling.
    /// Only update `last_seen` if this duration has passed since the last update.
    /// Set to Duration::ZERO to disable throttling (update on every heartbeat).
    pub heartbeat_throttle: Duration,
    /// Identifier for the deployment region (used in player info and room codes).
    pub region_id: String,
    /// Optional prefix prepended to generated room codes.
    pub room_code_prefix: Option<String>,
    /// Default spectator capacity for newly created rooms (issue #525).
    /// Mirrors validated `server.default_max_spectators`: `None` derives
    /// `2 * max_players` per room, `Some(0)` is unlimited, `Some(n > 0)`
    /// fixes the capacity.
    pub default_max_spectators: Option<u8>,
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("default_max_players", &self.default_max_players)
            .field("ping_timeout", &self.ping_timeout)
            .field("room_cleanup_interval", &self.room_cleanup_interval)
            .field("drain_grace", &self.drain_grace)
            .field("max_rooms_per_game", &self.max_rooms_per_game)
            .field("max_rooms", &self.max_rooms)
            .field("rate_limit_config", &self.rate_limit_config)
            .field("empty_room_timeout", &self.empty_room_timeout)
            .field("inactive_room_timeout", &self.inactive_room_timeout)
            .field("max_message_size", &self.max_message_size)
            .field("max_outbound_message_size", &self.max_outbound_message_size)
            .field("max_signal_bytes", &self.max_signal_bytes)
            .field("max_connection_info_bytes", &self.max_connection_info_bytes)
            .field("max_game_data_bytes", &self.max_game_data_bytes)
            .field("max_connections_per_ip", &self.max_connections_per_ip)
            .field("max_connections", &self.max_connections)
            .field("require_metrics_auth", &self.require_metrics_auth)
            .field(
                "metrics_auth_token",
                &self
                    .metrics_auth_token
                    .as_ref()
                    .map(|_| crate::config::REDACTED_SECRET),
            )
            .field("reconnection_window", &self.reconnection_window)
            .field("event_buffer_size", &self.event_buffer_size)
            .field("enable_reconnection", &self.enable_reconnection)
            .field("websocket_config", &self.websocket_config)
            .field("app_id_allowlist_enabled", &self.app_id_allowlist_enabled)
            .field("heartbeat_throttle", &self.heartbeat_throttle)
            .field("region_id", &self.region_id)
            .field("room_code_prefix", &self.room_code_prefix)
            .field("default_max_spectators", &self.default_max_spectators)
            .finish()
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            default_max_players: 8,
            ping_timeout: Duration::from_secs(30),
            room_cleanup_interval: Duration::from_secs(60),
            drain_grace: Duration::from_secs(30),
            max_rooms_per_game: crate::config::defaults::default_max_rooms_per_game(),
            max_rooms: crate::config::defaults::default_max_rooms(),
            rate_limit_config: RateLimitConfig::default(),
            empty_room_timeout: Duration::from_secs(300),
            inactive_room_timeout: Duration::from_secs(3600),
            max_message_size: 65536,                    // 64KB
            max_outbound_message_size: 8 * 1024 * 1024, // 8 MiB
            max_signal_bytes: 16384,                    // 16KB
            max_connection_info_bytes: 8192,            // 8KB
            max_game_data_bytes: None,
            max_connections_per_ip: crate::config::defaults::default_max_connections_per_ip(),
            max_connections: crate::config::defaults::default_max_connections(),
            require_metrics_auth: true,
            metrics_auth_token: None,
            reconnection_window: Duration::from_secs(300), // 5 minutes
            event_buffer_size: 100,
            enable_reconnection: true,
            websocket_config: crate::config::WebSocketConfig::default(),
            app_id_allowlist_enabled: false, // Disabled by default for backward compatibility
            heartbeat_throttle: Duration::from_secs(30), // 30 second update throttle by default
            region_id: "default".to_string(),
            room_code_prefix: None,
            default_max_spectators: None,
        }
    }
}

impl EnhancedGameServer {
    /// Construct the runtime server after validating every setting this type
    /// makes live.
    ///
    /// Validation runs before database initialization or background-task
    /// creation and shares its core rules with
    /// [`crate::config::validate_config_security`]. CORS policy and TLS
    /// certificate files remain listener-owned and must be validated by the
    /// embedding layer (the top-level validator does this for the shipped
    /// binary).
    ///
    /// Direct library construction deliberately permits zero room-operation
    /// rate budgets, which provide an explicit total-rejection policy and make
    /// rejection metrics deterministic in tests. A zero
    /// `max_signal_errors` budget likewise selects generic errors immediately.
    /// Metrics auth with no token is also fail-closed at the route (every scrape
    /// is unauthorized); the binary validator reports it as an operator error.
    /// Zero metrics-cache intervals are normalized to one second, a TTL below
    /// the refresh interval is rejected (the runtime would silently raise it),
    /// coordination settings are reserved, and relay/region strings are
    /// informational.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub async fn new(
        config: ServerConfig,
        protocol_config: crate::config::ProtocolConfig,
        relay_type_config: crate::config::RelayTypeConfig,
        session_config: crate::config::SessionConfig,
        turn_config: crate::config::TurnConfig,
        database_config: DatabaseConfig,
        metrics_config: crate::config::MetricsConfig,
        _coordination_config: crate::config::CoordinationConfig,
        transport_security: crate::config::TransportSecurityConfig,
        allowed_apps: Vec<AppRegistrationEntry>,
    ) -> anyhow::Result<Arc<Self>> {
        crate::config::validation::validate_constructor_inputs(
            &config,
            &protocol_config,
            &session_config,
            &turn_config,
            &transport_security,
            &allowed_apps,
            &relay_type_config,
            &metrics_config,
        )?;

        let database: Arc<dyn GameDatabase> =
            Arc::from(create_database(database_config.clone()).await?);
        database.initialize().await?;

        let instance_id = Uuid::new_v4();

        let metrics = Arc::new(crate::metrics::ServerMetrics::new());
        let rate_limiter = Arc::new(RoomRateLimiter::with_metrics(
            config.rate_limit_config.clone(),
            metrics.clone(),
        ));
        let _rate_limit_cleanup = rate_limiter.clone().start_cleanup_task()?;

        let cache_refresh_interval =
            Duration::from_secs(metrics_config.dashboard_cache_refresh_interval_secs.max(1));
        let cache_ttl = Duration::from_secs(metrics_config.dashboard_cache_ttl_secs.max(1));
        let history_capacity = DashboardMetricsCache::history_capacity_for_window(
            cache_refresh_interval,
            metrics_config.dashboard_cache_history_window_secs.max(1),
        );
        let dashboard_metrics_cache = Arc::new(DashboardMetricsCache::new(
            cache_refresh_interval,
            cache_ttl,
            metrics.clone(),
            history_capacity,
            &metrics_config.dashboard_cache_history_fields,
        ));
        // Set up process-local coordination behind the extension interfaces.
        let distributed_lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::new());
        let message_coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_millis(config.websocket_config.slow_consumer_timeout_ms),
            metrics.clone(),
        ));

        let connection_manager = Arc::new(ConnectionManager::new(
            config.max_connections,
            config.max_connections_per_ip,
            metrics.clone(),
            message_coordinator.clone(),
            // Per-connection delivery ledgers exist only when RelayStats
            // emission is enabled, keeping the delivery hot path at a single
            // cheap registry miss otherwise.
            config.websocket_config.delivery_stats_interval_secs > 0,
            (
                config.rate_limit_config.max_inbound_error_replies,
                config.rate_limit_config.time_window,
            ),
        ));

        // Initialize reconnection manager if enabled (in-memory only). Built
        // before the room coordinator and spectator service so both can record
        // their room-uniform broadcasts for reconnection replay.
        let reconnection_manager = if config.enable_reconnection {
            Some(Arc::new(crate::reconnection::ReconnectionManager::new(
                config.reconnection_window.as_secs(),
                config.event_buffer_size,
                metrics.clone(),
            )))
        } else {
            None
        };

        let room_coordinator = Arc::new(InMemoryRoomOperationCoordinator::new(
            message_coordinator.clone(),
            database.clone(),
            reconnection_manager.clone(),
        ));

        // Initialize public app-ID access policy based on configuration.
        let app_id_allowlist = if config.app_id_allowlist_enabled {
            if allowed_apps.is_empty() {
                tracing::warn!(
                    "App-ID allowlist enforcement is enabled but no allowed_apps are configured; \
                     every app-ID handshake will be rejected"
                );
            } else {
                tracing::info!(
                    app_count = allowed_apps.len(),
                    "App-ID allowlist enabled with configured applications"
                );
            }
            Arc::new(crate::auth::AppIdAllowlist::with_metrics(
                allowed_apps,
                metrics.clone(),
            )?)
        } else {
            Arc::new(crate::auth::AppIdAllowlist::disabled())
        };

        let room_applications = Arc::new(DashMap::new());
        let shutdown_drain_timing = Arc::new(OnceLock::new());
        let (shutdown_drain_tx, _) = watch::channel(false);
        let shutdown_drain_commit_gate = Arc::new(StdMutex::new(()));
        let spectator_service = SpectatorService::new(
            database.clone(),
            room_coordinator.clone(),
            message_coordinator.clone(),
            Arc::clone(&distributed_lock),
            Arc::clone(&metrics),
            room_applications.clone(),
            protocol_config.clone(),
            reconnection_manager.clone(),
            Arc::clone(&connection_manager),
            Arc::clone(&rate_limiter),
            Arc::clone(&shutdown_drain_timing),
            Arc::clone(&shutdown_drain_commit_gate),
            shutdown_drain_tx.subscribe(),
        );
        let server = Arc::new(Self {
            database,
            connection_manager,
            config,
            protocol_config,
            relay_type_config,
            session_config: Arc::new(session_config),
            turn_config: Arc::new(turn_config),
            rate_limiter,
            metrics,
            message_coordinator,
            room_coordinator,
            distributed_lock,
            instance_id,
            reconnection_manager,
            app_id_allowlist,
            connect_token_keys: crate::security::connect_token::ConnectTokenKeyState::default(),
            connect_token_required: std::sync::atomic::AtomicBool::new(false),
            room_applications,
            active_session_plans: Arc::new(DashMap::new()),
            pending_session_replans: DashMap::new(),
            pending_durable_player_detaches: Arc::new(DashMap::new()),
            pending_authority_releases: Arc::new(DashMap::new()),
            pending_creation_rollbacks: Arc::clone(&spectator_service.pending_creation_rollbacks),
            moderation_player_gates: RoutingGateRegistry::default(),
            abandoned_room_workers: maintenance_workers::MaintenanceWorkers::default(),
            abandoned_room_deletion_workers: maintenance_workers::MaintenanceWorkers::default(),
            durable_detach_workers: maintenance_workers::MaintenanceWorkers::default(),
            expired_reconnect_workers: maintenance_workers::MaintenanceWorkers::default(),
            session_repair_workers: maintenance_workers::MaintenanceWorkers::default(),
            missing_room_workers: maintenance_workers::MaintenanceWorkers::default(),
            unregister_workers: maintenance_workers::MaintenanceWorkers::default(),
            #[cfg(test)]
            fail_retain_room_publication_snapshot: AtomicBool::new(false),
            #[cfg(test)]
            reconnect_teardown_test_gate: StdMutex::new(None),
            #[cfg(test)]
            missing_lifecycle_leave_test_gate: StdMutex::new(None),
            #[cfg(test)]
            moderation_eviction_test_gate: StdMutex::new(None),
            #[cfg(test)]
            moderation_lifecycle_test_gate: StdMutex::new(None),
            #[cfg(all(test, signal_fish_repository_tests))]
            shutdown_drain_attempt_tx: StdMutex::new(None),
            #[cfg(test)]
            scripted_room_codes: StdMutex::new(VecDeque::new()),
            #[cfg(test)]
            owned_room_operation_panic: Arc::new(AtomicU8::new(0)),
            #[cfg(test)]
            owned_room_supervisor_panic: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            coordination_lock_ttl_override_ms: AtomicU64::new(0),
            spectator_service,
            transport_security,
            dashboard_metrics_cache: dashboard_metrics_cache.clone(),
            shutdown_drain_timing,
            #[cfg(all(feature = "core-runtimes", unix))]
            core_runtimes: OnceLock::new(),
            shutdown_drain_commit_gate,
            shutdown_drain_tx,
            metrics_rejection_log: crate::websocket::RejectionLogThrottle::new(),
            metrics_truncation_log: crate::websocket::RejectionLogThrottle::new(),
            upgrade_rejection_log: crate::websocket::UpgradeRejectionLogThrottle::new(),
            active_socket_tasks: AtomicUsize::new(0),
            active_socket_tasks_notify: Notify::new(),
        });

        // Start background work only after every fallible constructor step has
        // succeeded. The refresh loop holds weak owners and stops when this
        // cache/database pair is released.
        drop(
            server
                .dashboard_metrics_cache
                .spawn(Arc::clone(&server.database)),
        );

        Ok(server)
    }

    /// Throttled warning channel for unauthorized metrics-scrape attempts.
    pub(crate) fn metrics_rejection_log(&self) -> &crate::websocket::RejectionLogThrottle {
        &self.metrics_rejection_log
    }

    /// Throttled warning channel for metrics-response truncation events.
    pub(crate) fn metrics_truncation_log(&self) -> &crate::websocket::RejectionLogThrottle {
        &self.metrics_truncation_log
    }

    /// Throttled warning channel for rejected WebSocket upgrades, keyed per
    /// source so distinct peers keep their own first warnings.
    pub(crate) fn upgrade_rejection_log(&self) -> &crate::websocket::UpgradeRejectionLogThrottle {
        &self.upgrade_rejection_log
    }

    pub async fn dashboard_metrics_view(&self) -> DashboardMetricsView {
        self.dashboard_metrics_cache.view().await
    }

    /// Run each larger room on one of these cores (#2021). Call it before the
    /// first connection; only the first call counts.
    #[cfg(all(feature = "core-runtimes", unix))]
    pub fn run_larger_rooms_on(&self, cores: &crate::websocket::CoreThreads) {
        let _ = self.core_runtimes.set(Arc::clone(cores.runtimes()));
    }

    #[cfg(all(feature = "core-runtimes", unix))]
    pub(crate) fn core_runtimes(&self) -> Option<&Arc<crate::websocket::CoreRuntimes>> {
        self.core_runtimes.get()
    }

    /// Per-session record registry when the database backend tracks one
    /// (issues #708, #763). `None` backends keep the `/metrics/sessions`
    /// surface reporting itself unavailable.
    pub(crate) fn session_records(
        &self,
    ) -> Option<std::sync::Arc<crate::session_records::SessionRecords>> {
        self.database.session_records()
    }

    /// Identifier for the current deployment region.
    pub fn region_id(&self) -> &str {
        &self.config.region_id
    }

    /// Optional room-code prefix configured for this deployment.
    pub fn room_code_prefix(&self) -> Option<&str> {
        self.config.room_code_prefix.as_deref()
    }

    fn generate_region_room_code(&self) -> String {
        #[cfg(test)]
        if let Some(code) = self
            .scripted_room_codes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
        {
            return code;
        }

        room_codes::generate_region_room_code(
            &self.protocol_config,
            self.config.room_code_prefix.as_deref(),
        )
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    fn script_room_codes_for_test(&self, codes: impl IntoIterator<Item = &'static str>) {
        self.scripted_room_codes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend(codes.into_iter().map(str::to_string));
    }

    /// The server's own distributed-lock instance, for tests that must probe
    /// the live lease state of a hold (issue #550 lease-renewal coverage).
    /// Used only by repository-only test modules, so it is gated out of
    /// packaged builds together with them.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn distributed_lock_for_test(&self) -> Arc<dyn DistributedLock> {
        Arc::clone(&self.distributed_lock)
    }

    /// Register a new client connection.
    ///
    /// The connection is registered with a detached close signal: delivery
    /// failures still prune it from routing, but there are no socket tasks to
    /// tear down. The WebSocket layer uses
    /// [`register_client_with_close`](Self::register_client_with_close) so
    /// slow-consumer disconnects actually close the socket.
    pub async fn register_client(
        &self,
        sender: mpsc::Sender<Arc<ServerMessage>>,
        client_addr: SocketAddr,
    ) -> Result<PlayerId, RegisterClientError> {
        self.register_client_with_close(sender, ConnectionCloseSignal::detached(), client_addr)
            .await
    }

    /// Register a new client connection along with the close signal that lets
    /// the delivery layer terminate it (slow consumer, server-side eviction).
    pub async fn register_client_with_close(
        &self,
        sender: mpsc::Sender<Arc<ServerMessage>>,
        close: ConnectionCloseSignal,
        client_addr: SocketAddr,
    ) -> Result<PlayerId, RegisterClientError> {
        if self.is_draining() {
            return Err(RegisterClientError::ServerDraining);
        }
        let player_id = self
            .connection_manager
            .register_client(sender, close, client_addr, self.instance_id)
            .await?;
        if self.is_draining() {
            self.connection_manager
                .request_close_for(&player_id, CloseReason::Shutdown);
        }
        Ok(player_id)
    }

    pub(crate) async fn register_classified_client_with_close(
        &self,
        sender: crate::coordination::outbound_queue::OutboundSender,
        close: ConnectionCloseSignal,
        client_addr: SocketAddr,
    ) -> Result<PlayerId, RegisterClientError> {
        if self.is_draining() {
            return Err(RegisterClientError::ServerDraining);
        }
        let player_id = self
            .connection_manager
            .register_classified_client(
                DeliverySender::classified(sender),
                close,
                client_addr,
                self.instance_id,
            )
            .await?;
        if self.is_draining() {
            self.connection_manager
                .request_close_for(&player_id, CloseReason::Shutdown);
        }
        Ok(player_id)
    }

    /// Record inbound activity for a client so the activity reaper
    /// (`server.ping_timeout`) treats it as alive. Called for accepted routed
    /// client messages and valid roomless frames — not just `Ping` — because a
    /// client streaming game data at a high rate without heartbeats is
    /// emphatically alive.
    pub(crate) fn record_client_activity(&self, player_id: &PlayerId) {
        self.connection_manager.record_ping(player_id);
    }

    /// Update a client's preferred game data encoding.
    pub fn set_client_game_data_format(&self, player_id: &PlayerId, format: GameDataEncoding) {
        self.connection_manager
            .set_game_data_format(player_id, format);
    }

    /// Fetch the negotiated game data encoding for a client.
    pub fn client_game_data_format(&self, player_id: &PlayerId) -> GameDataEncoding {
        self.connection_manager.game_data_format(player_id)
    }

    /// Persist the negotiated protocol version + transport/topology capabilities
    /// for a client (mirrors [`set_client_game_data_format`](Self::set_client_game_data_format)).
    pub(crate) fn set_client_protocol(&self, player_id: &PlayerId, protocol: NegotiatedProtocol) {
        self.connection_manager.set_protocol(player_id, protocol);
    }

    pub(crate) fn set_client_room_operation_ids(&self, player_id: &PlayerId, enabled: bool) {
        self.connection_manager
            .set_room_operation_ids(player_id, enabled);
    }

    pub(crate) fn client_supports_room_operation_ids(&self, player_id: &PlayerId) -> bool {
        self.connection_manager
            .supports_room_operation_ids(player_id)
    }

    pub(crate) fn set_client_addressed_binary(&self, player_id: &PlayerId, enabled: bool) {
        self.connection_manager
            .set_addressed_binary(player_id, enabled);
    }

    pub(crate) fn supports_addressed_game_data(&self) -> bool {
        self.message_coordinator.supports_addressed_game_data()
    }

    pub(crate) fn client_supports_addressed_binary(&self, player_id: &PlayerId) -> bool {
        self.connection_manager.supports_addressed_binary(player_id)
    }

    pub(crate) fn set_client_compact_game_data(&self, player_id: &PlayerId, enabled: bool) {
        self.connection_manager
            .set_compact_game_data(player_id, enabled);
    }

    /// Record the codecs that this connection negotiated (#2057).
    pub(crate) fn set_client_game_data_codecs(
        &self,
        player_id: &PlayerId,
        codecs: crate::protocol::compact::GameDataCodecSet,
    ) {
        self.connection_manager
            .set_game_data_codecs(player_id, codecs);
    }

    /// Whether this connection negotiated `compact_game_data` (#2049).
    pub(crate) fn client_supports_compact_game_data(&self, player_id: &PlayerId) -> bool {
        self.connection_manager
            .supports_compact_game_data(player_id)
    }

    /// Fetch the negotiated protocol capabilities for a client (defaults to v2 relay-only).
    pub(crate) fn client_protocol(&self, player_id: &PlayerId) -> NegotiatedProtocol {
        self.connection_manager.protocol(player_id)
    }

    /// Read the version used for session membership attribution.
    pub(crate) fn client_protocol_version(&self, player_id: &PlayerId) -> u16 {
        self.connection_manager
            .project_protocol(player_id, |protocol| protocol.version)
            .unwrap_or(crate::config::SERVER_MIN_PROTOCOL_VERSION)
    }

    /// Check a seat fill against the room's running session.
    pub(super) fn client_supports_sticky_plan(
        &self,
        player_id: &PlayerId,
        stored: &session_policy::ActiveSessionPlan,
    ) -> bool {
        self.connection_manager
            .project_protocol(player_id, |protocol| {
                session_policy::joiner_supports_sticky_plan(protocol, stored)
            })
            .unwrap_or(false)
    }

    /// Persist the client's last-reported data-path transport state (mirrors
    /// [`set_client_protocol`](Self::set_client_protocol)). Driven by the v3-only
    /// [`ClientMessage::TransportStatus`](crate::protocol::ClientMessage::TransportStatus).
    pub(crate) fn set_client_transport_status(
        &self,
        player_id: &PlayerId,
        transport: Transport,
        connected: bool,
    ) -> TransportStatusUpdate {
        self.connection_manager
            .set_transport_status(player_id, transport, connected)
    }

    /// Fetch the client's last-reported data-path transport state, or `None` if it
    /// has not reported one (the relay floor is the implicit default). Mirrors
    /// [`client_protocol`](Self::client_protocol). Consumed by tests and the future
    /// targeted-relay path; not yet read in production.
    #[allow(dead_code)]
    pub(crate) fn client_transport_status(
        &self,
        player_id: &PlayerId,
    ) -> Option<(Transport, bool)> {
        self.connection_manager.transport_status(player_id)
    }

    /// Whether the client negotiated protocol v3+ (the single unshipped
    /// "current" version). Gates ALL additive emission over the frozen v2 floor:
    /// the WebRTC signaling surface AND the delivery reliability surface
    /// (`GameData.seq`/`epoch` stamps + `RelayStats`).
    pub fn client_supports_v3(&self, player_id: &PlayerId) -> bool {
        self.connection_manager.supports_v3(player_id)
    }

    /// Whether the client negotiated support for the given transport.
    pub fn client_supports_transport(&self, player_id: &PlayerId, transport: Transport) -> bool {
        self.connection_manager
            .supports_transport(player_id, transport)
    }

    /// Attach the accepted public app-ID context to a connected client.
    pub fn set_client_app_context(&self, player_id: &PlayerId, app_context: AppContext) {
        self.connection_manager
            .set_app_context(player_id, app_context);
    }

    /// Fetch the public app-ID context for a connected client, if known.
    pub fn client_app_context(&self, player_id: &PlayerId) -> Option<AppContext> {
        self.connection_manager.app_context(player_id)
    }

    /// Atomically replace the configured application allowlist (issue #522).
    ///
    /// The replacement set passes the exact startup gate before the swap; a
    /// rejected set keeps the previous one active. Handshakes already in
    /// flight complete against the set they resolved; every subsequent
    /// handshake resolves against the new set. Revoking a live connection
    /// stays a restart/tenant-level action by design. Open-mode deployments
    /// (allowlist enforcement disabled) report the call as a no-op.
    ///
    /// The per-app `app_relay_bytes` series of revoked IDs is pruned with the
    /// swap (issue #552), so departed tenants leave no forever-resident
    /// observability residue.
    pub fn reload_allowed_apps(
        &self,
        entries: Vec<crate::config::AppRegistrationEntry>,
    ) -> Result<crate::auth::AllowedAppsReload, crate::auth::AuthError> {
        let reload = self.app_id_allowlist.reload(entries)?;
        if reload.applied {
            // App UUIDs derive deterministically from the configured ID
            // strings, so the revoked set maps 1:1 onto metric series keys.
            let revoked: Vec<Uuid> = reload
                .removed
                .iter()
                .map(|app_id| crate::auth::middleware::deterministic_uuid(app_id))
                .collect();
            let pruned = self.metrics.prune_app_relay_series(&revoked);
            tracing::info!(
                added = ?reload.added,
                removed = ?reload.removed,
                pruned_relay_series = pruned,
                "App-ID allowlist reloaded; other configuration changes (besides the \
                 connect-token key) still require a restart"
            );
        }
        Ok(reload)
    }

    /// Install (or remove) the tenant `connect_token` verification key from
    /// loaded configuration (issue #517).
    ///
    /// Called by the embedding layer at startup and on SIGHUP reload. The
    /// key is public material; the private key stays in the control plane.
    /// Removing a previously installed key is deliberate: tokens are refused
    /// fail-closed while no key is configured. Also installs the
    /// server-global enforcement posture (`security.connect_token.required`,
    /// issue #574) with the key. Returns whether a key is now active, so
    /// callers can log the posture change.
    ///
    /// Fails without touching the running key or posture when the configured
    /// key does not parse, so a reload with a corrupt key keeps both.
    pub fn install_connect_token_key(
        &self,
        security: &crate::config::SecurityConfig,
    ) -> anyhow::Result<bool> {
        let verifier = match &security.connect_token {
            Some(connect_token) => {
                let key = crate::security::connect_token::ConnectTokenVerifier::from_encoded_key(
                    &connect_token.public_key,
                )
                .map_err(|error| anyhow::anyhow!("security.connect_token: {error}"))?;
                Some(Arc::new(key))
            }
            None => None,
        };
        // Store the posture BEFORE the key: arming then publishes
        // required-with-old-key (a token-less handshake is refused — the
        // fail-closed direction) for the sub-instant until the key lands;
        // disarming publishes no-key-with-required (both refusal classes
        // stay fail-closed) until the posture drops. The reverse order
        // would open a required-but-unenforced window on arming.
        let required = security.connect_token_required();
        self.connect_token_required
            .store(required, std::sync::atomic::Ordering::Release);
        self.connect_token_keys.replace(verifier);
        Ok(security.connect_token.is_some())
    }

    /// Whether a connect-token verification key is currently installed
    /// (issue #517). Introspection for operators and tests; the connection
    /// path refuses presented tokens when this is `false`.
    #[must_use]
    pub fn connect_token_verification_enabled(&self) -> bool {
        self.connect_token_keys.current().is_some()
    }

    /// The server-global tenant-credential enforcement posture (issue
    /// #574): `security.connect_token.required` as installed by the
    /// embedding layer. Applications whose allowlist entry carries no
    /// per-app `require_connect_token` override inherit this flag.
    #[must_use]
    pub fn connect_token_required(&self) -> bool {
        self.connect_token_required
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Verify one presented tenant `connect_token` against the configured
    /// key at the current Unix time (issue #517).
    pub fn verify_connect_token(
        &self,
        presented_app_id: &str,
        token: &str,
    ) -> Result<(), crate::security::connect_token::ConnectTokenError> {
        // Thin clock wrapper (injectable-time convention): all logic lives
        // in `verify_connect_token_at`.
        let now_unix_secs = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        {
            Ok(elapsed) => i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX),
            Err(error) => {
                // A clock before the epoch breaks every `exp` comparison in
                // unpredictable ways; refuse closed rather than guess.
                tracing::warn!(
                    error = %error,
                    "system clock is before the Unix epoch; refusing connect-token verification"
                );
                return Err(crate::security::connect_token::ConnectTokenError::Expired);
            }
        };
        self.verify_connect_token_at(presented_app_id, token, now_unix_secs)
    }

    /// [`Self::verify_connect_token`] with the Unix time injected.
    pub fn verify_connect_token_at(
        &self,
        presented_app_id: &str,
        token: &str,
        now_unix_secs: i64,
    ) -> Result<(), crate::security::connect_token::ConnectTokenError> {
        let Some(verifier) = self.connect_token_keys.current() else {
            return Err(crate::security::connect_token::ConnectTokenError::NoKeyConfigured);
        };
        verifier
            .verify(token, presented_app_id, now_unix_secs)
            .map(|_| ())
    }

    /// Resolve the sender's relay-relevant allowlist policy (issue #530), or
    /// `None` when the deployment runs open mode.
    ///
    /// Open-mode application identity is a client-chosen, unauthenticated
    /// label, so it is not a billable identity and never carries a relay
    /// budget override; per-app attribution and overrides apply only when
    /// `security.enforce_app_id_allowlist` is enabled.
    pub fn client_app_relay_policy(
        &self,
        player_id: &PlayerId,
    ) -> Option<crate::rate_limit::AppRelayPolicy> {
        if !self.config.app_id_allowlist_enabled {
            return None;
        }
        self.connection_manager.app_relay_policy(player_id)
    }

    pub(crate) fn set_client_reconnection_identity(
        &self,
        player_id: &PlayerId,
        identity: Option<Arc<str>>,
    ) {
        self.connection_manager
            .set_reconnection_identity(player_id, identity);
    }

    pub(crate) fn client_reconnection_identity(&self, player_id: &PlayerId) -> Option<Arc<str>> {
        self.connection_manager.reconnection_identity(player_id)
    }

    /// Fetch just the application UUID for a connected client.
    pub fn client_app_id(&self, player_id: &PlayerId) -> Option<Uuid> {
        self.connection_manager.app_id(player_id)
    }

    /// Persist a room -> application mapping before publishing it in the
    /// process-local relay cache. Persistence is the authorization authority;
    /// callers must fail closed rather than accepting a cache-only owner.
    pub async fn record_room_application(&self, room_id: &RoomId, app_id: Uuid) -> Result<()> {
        self.database
            .set_room_application_id(room_id, app_id)
            .await?;
        self.cache_room_application(room_id, app_id);
        Ok(())
    }

    fn cache_room_application(&self, room_id: &RoomId, app_id: Uuid) {
        self.room_applications.insert(*room_id, app_id);
    }

    /// Lookup the owning application for a room, if any.
    pub fn room_application_id(&self, room_id: &RoomId) -> Option<Uuid> {
        self.room_applications
            .get(room_id)
            .map(|entry| *entry.value())
    }

    /// Remove the process-local room -> application cache after storage has
    /// already confirmed the room is deleted.
    pub fn clear_room_application(&self, room_id: &RoomId) {
        self.room_applications.remove(room_id);
    }

    /// Determine whether the client expects a binary payload for the given encoding.
    pub fn prefers_encoding(&self, player_id: &PlayerId, encoding: GameDataEncoding) -> bool {
        self.connection_manager
            .prefers_encoding(player_id, encoding)
    }

    /// Connect a client with a specific player ID — a test-fixture primitive,
    /// deliberately NOT the embedder admission path.
    ///
    /// Unlike the wire path (`register_classified_client_with_close`), this
    /// registration bypasses every admission gate: the per-IP connection cap,
    /// the server-wide ceiling, and the shutdown-drain refusal. It also
    /// inserts an attacker-chosen map key, so it can replace an existing
    /// entry — impossible on the wire, where registration always mints a
    /// fresh UUID. Kept public (hidden from docs) for in-crate and integration
    /// test harnesses that hydrate server state; embedders must not use it to
    /// fabricate identity collisions or to bypass admission, and production
    /// connections must arrive through the WebSocket route.
    #[doc(hidden)]
    pub async fn connect_client(
        &self,
        player_id: PlayerId,
        sender: mpsc::Sender<Arc<ServerMessage>>,
    ) {
        let addr = SocketAddr::from(([127, 0, 0, 1], 0));
        self.connection_manager
            .connect_test_client(player_id, sender, addr)
            .await;
        tracing::info!(%player_id, instance_id = %self.instance_id, "Client connected");
    }

    /// Assign a connected client to a room (used by integration tests that hydrate server state).
    pub async fn assign_client_to_room(&self, player_id: &PlayerId, room_id: RoomId) {
        let Some(lifecycle) = self.connection_manager.client_lifecycle(player_id) else {
            return;
        };
        let _lifecycle_guard = lifecycle.lock().await;
        if lifecycle.player_id() != *player_id
            || !self
                .connection_manager
                .lifecycle_matches(player_id, &lifecycle)
        {
            return;
        }
        self.connection_manager
            .assign_client_to_room(player_id, room_id)
            .await;
    }

    /// Disconnect a client (alias for unregister_client for testing compatibility)
    pub async fn disconnect_client(self: &Arc<Self>, player_id: &PlayerId) {
        self.unregister_client(player_id).await;
    }

    /// Unregister the current socket, sharing any teardown already in progress.
    /// A missing socket is a no-op. Maintenance retries an interrupted attempt.
    pub async fn unregister_client(self: &Arc<Self>, player_id: &PlayerId) {
        if let Some(lifecycle) = self.connection_manager.client_lifecycle(player_id) {
            self.unregister_client_with_lifecycle(lifecycle).await;
        }
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn pause_admission_for_test(
        &self,
        client_addr: SocketAddr,
    ) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        self.connection_manager
            .pause_admission_for_test(client_addr)
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn fail_admission_for_test(
        &self,
        client_addr: SocketAddr,
    ) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        self.connection_manager.fail_admission_for_test(client_addr)
    }

    pub(crate) fn client_lifecycle(&self, player_id: &PlayerId) -> Option<Arc<ClientLifecycle>> {
        self.connection_manager.client_lifecycle(player_id)
    }

    pub(crate) async fn unregister_client_with_lifecycle(
        self: &Arc<Self>,
        lifecycle: Arc<ClientLifecycle>,
    ) {
        let Some(mut attempt) = lifecycle.start_unregister() else {
            lifecycle.wait_for_unregister().await;
            return;
        };
        let server = Arc::clone(self);
        let task = tokio::spawn(async move {
            let _lifecycle_guard = Arc::clone(&lifecycle).lock_owned().await;
            let player_id = lifecycle.player_id();
            if !server
                .connection_manager
                .lifecycle_matches(&player_id, &lifecycle)
            {
                attempt.complete();
                return;
            }
            server
                .connection_manager
                .request_close_for(&player_id, CloseReason::Unregistered);
            server.unregister_client_locked(&player_id).await;
            if !server
                .connection_manager
                .lifecycle_matches(&player_id, &lifecycle)
            {
                attempt.complete();
            }
        });
        if let Err(error) = task.await {
            tracing::error!(%error, "Owned client unregister transaction failed");
        }
    }

    /// Capture reconnect state and detach the client while its lifecycle is locked.
    async fn unregister_client_locked(self: &Arc<Self>, player_id: &PlayerId) {
        let lifecycle = self.connection_manager.client_lifecycle(player_id);
        if let Some(lifecycle) = &lifecycle {
            lifecycle.retain_unregister_retry();
        }
        let room_id_opt = self.get_client_room(player_id).await;
        let departure = lifecycle.and_then(|lifecycle| lifecycle.unregister_departure(room_id_opt));
        // One authoritative snapshot supplies every reconnect-restoration
        // field. A missing player/room or storage error must not degrade into a
        // pending record with `was_authority = false` and no player metadata.
        let reconnect_snapshot = if let Some(room_id) = room_id_opt {
            let _room_guard = self
                .message_coordinator
                .lock_room_event_mutation(&room_id)
                .await;
            match self
                .database
                .get_room_player_snapshot(&room_id, player_id)
                .await
            {
                Ok(Some(snapshot)) => match snapshot.player {
                    Some(player_info) => Some((
                        room_id,
                        snapshot.authority_player == Some(*player_id),
                        player_info,
                    )),
                    None => {
                        tracing::warn!(%player_id, %room_id, "Assigned player was absent from the reconnect room snapshot");
                        None
                    }
                },
                Ok(None) => {
                    tracing::warn!(%player_id, %room_id, "Assigned reconnect room was absent from storage");
                    None
                }
                Err(error) => {
                    tracing::warn!(%player_id, %room_id, %error, "Failed to capture reconnect room snapshot");
                    None
                }
            }
        } else {
            None
        };

        // Clean up spectator state (if this client was observing a room)
        let should_send_spectator_detach = || !self.is_draining();
        let _ = self
            .spectator_service
            .detach_if(
                player_id,
                SpectatorStateChangeReason::Disconnected,
                &should_send_spectator_detach,
                self.shutdown_drain_receiver(),
            )
            .await;

        let mut registered_reconnect = match (&self.reconnection_manager, &departure) {
            (Some(manager), Some(progress)) => {
                manager.pending_reconnection_room(player_id).await == Some(progress.room_id)
            }
            _ => false,
        };

        // Register disconnection for potential reconnection (before removing from room)
        if self.is_draining() {
            self.connection_manager
                .request_close_for(player_id, CloseReason::Shutdown);
            self.discard_pre_issued_reconnection_token(player_id).await;
        } else if let Some((room_id, was_authority, player_info)) = reconnect_snapshot {
            // Boxed, like the room departure below: each closing connection
            // keeps its unregister task until cleanup ends, so a large inline
            // step would be held by every connection of a mass disconnect (#2019).
            registered_reconnect = Box::pin(self.register_disconnection_for_reconnect(
                player_id,
                room_id,
                was_authority,
                player_info,
            ))
            .await;
        } else if room_id_opt.is_none() {
            // No room to reconnect into: any token pre-issued at an earlier
            // join must not outlive the connection (bounded-map contract).
            self.discard_pre_issued_reconnection_token(player_id).await;
        }

        #[cfg(test)]
        if registered_reconnect {
            self.pause_after_reconnect_registration_for_test().await;
        }

        if self.is_draining() {
            self.connection_manager
                .request_close_for(player_id, CloseReason::Shutdown);
            // Stop routing before quiet room cleanup so shutdown teardown cannot
            // enqueue normal room-leave traffic ahead of the semantic close.
            if let Err(e) = self
                .message_coordinator
                .unregister_local_client(player_id)
                .await
            {
                tracing::warn!(%player_id, "Failed to unregister client from coordinator: {}", e);
            }

            if let Some(room_id) = room_id_opt {
                tracing::info!(%player_id, %room_id, draining = true, "Removing player from room during unregister");
                self.remove_player_for_shutdown_drain(player_id, &room_id)
                    .await;
            }
        } else {
            // Remove from room if joined
            if let Some(progress) = &departure {
                let room_id = progress.room_id;
                tracing::info!(%player_id, %room_id, draining = false, "Removing player from room during unregister");
                Box::pin(self.leave_room_for_unregister(player_id, Arc::clone(progress))).await;
                if !self.is_draining() && !progress.finished() {
                    return;
                }
            }

            if self.is_draining() {
                self.connection_manager
                    .request_close_for(player_id, CloseReason::Shutdown);
                if registered_reconnect {
                    self.discard_pending_reconnection_for_shutdown_drain(player_id)
                        .await;
                }
                // Stop routing before any remaining quiet room cleanup.
                if let Err(e) = self
                    .message_coordinator
                    .unregister_local_client(player_id)
                    .await
                {
                    tracing::warn!(%player_id, "Failed to unregister client from coordinator: {}", e);
                }
                if let Some(room_id) = self.get_client_room(player_id).await {
                    tracing::info!(%player_id, %room_id, draining = true, "Removing player from room during unregister");
                    self.remove_player_for_shutdown_drain(player_id, &room_id)
                        .await;
                }
            } else {
                // Unregister from the message coordinator BEFORE tearing the socket
                // down: once routing stops, no new message can be enqueued into a
                // connection whose send task is already flushing its final drain.
                if let Err(e) = self
                    .message_coordinator
                    .unregister_local_client(player_id)
                    .await
                {
                    tracing::warn!(%player_id, "Failed to unregister client from coordinator: {}", e);
                }
            }
        }

        if self.is_draining() {
            self.connection_manager
                .request_close_for(player_id, CloseReason::Shutdown);
            if registered_reconnect {
                self.discard_pending_reconnection_for_shutdown_drain(player_id)
                    .await;
            }
        }

        // Remove client connection (also requests the socket tasks to close).
        // Nothing below uses the removed entry. Dropping it here keeps it out of
        // the rare shutdown await, where it would add two 520-byte copies to every
        // unregister future (#2019).
        let removed = self
            .connection_manager
            .remove_client_for_unregistration(player_id, || self.is_draining())
            .map(|(connection, close_reason)| {
                drop(connection);
                close_reason
            });
        if let Some(close_reason) = removed {
            if close_reason == CloseReason::Shutdown && registered_reconnect {
                self.discard_pending_reconnection_for_shutdown_drain(player_id)
                    .await;
            }
            self.metrics.decrement_active_connections();
        }

        tracing::info!(%player_id, instance_id = %self.instance_id, "Client unregistered");
    }

    pub async fn get_client_room(&self, player_id: &PlayerId) -> Option<RoomId> {
        self.connection_manager.get_client_room(player_id)
    }

    pub fn database(&self) -> &dyn GameDatabase {
        self.database.as_ref()
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn fail_retain_room_publication_snapshot_for_test(&self, fail: bool) {
        self.fail_retain_room_publication_snapshot
            .store(fail, std::sync::atomic::Ordering::Release);
    }

    /// Shrink every coordination-lock lease on this server instance to
    /// `millis` (`0` restores the production constants). Instance-local, so
    /// concurrent tests never see each other's override.
    ///
    /// Gated like the `*_tests.rs` modules that call it: the packaged-crate
    /// build runs `--lib` without `signal_fish_repository_tests`, so a
    /// `#[cfg(test)]`-only setter would be dead code under `-D warnings`
    /// there (the package-contents gate caught exactly that).
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn coordination_lock_ttl_override_ms_for_test(&self, millis: u64) {
        self.coordination_lock_ttl_override_ms
            .store(millis, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn panic_owned_room_operation_for_test(&self, point: OwnedRoomOperationPanicPoint) {
        self.owned_room_operation_panic
            .store(point as u8, std::sync::atomic::Ordering::Release);
    }

    /// Arm a one-shot panic at the top of the owned reconnect transaction's
    /// in-task unwind supervisor (see the field docs). Callers live in the
    /// repository-only test modules, so the helper carries the same
    /// repository-only gate they do.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn panic_owned_room_supervisor_for_test(&self) {
        self.owned_room_supervisor_panic
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    fn trigger_owned_room_supervisor_panic_for_test(&self) {
        if self
            .owned_room_supervisor_panic
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            panic!("injected owned room-operation supervisor panic");
        }
    }

    #[cfg(test)]
    pub(crate) fn trigger_owned_room_operation_panic_for_test(
        &self,
        point: OwnedRoomOperationPanicPoint,
    ) {
        if self
            .owned_room_operation_panic
            .compare_exchange(
                point as u8,
                0,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
        {
            panic!("injected owned room-operation panic");
        }
    }

    async fn send_unexpected_room_operation_failure(
        &self,
        player_id: PlayerId,
        operation_id: Option<RoomOperationId>,
        reason: &'static str,
    ) -> bool {
        let Some(operation_id) = operation_id else {
            return false;
        };
        // Charged like every polite per-frame reply (issue #518): a stream of
        // internally-failed operations is the same one-write-one-reply
        // amplification channel as refused-operation spam.
        match self
            .send_room_operation_failure_to_player(
                &player_id,
                operation_id,
                reason,
                Some(ErrorCode::InternalError),
            )
            .await
        {
            Ok(()) => true,
            Err(error) => {
                tracing::error!(%player_id, %operation_id, %error, "Failed to send unexpected room-operation failure");
                false
            }
        }
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn install_reconnect_teardown_test_gate(&self) -> Arc<ReconnectTeardownTestGate> {
        let gate = Arc::new(ReconnectTeardownTestGate::default());
        *self
            .reconnect_teardown_test_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&gate));
        gate
    }

    /// Signal the next shutdown drain attempt, before it acquires the commit gate.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn notify_next_shutdown_drain_attempt_for_test(
        &self,
        tx: std::sync::mpsc::Sender<()>,
    ) {
        *self
            .shutdown_drain_attempt_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(tx);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn signal_shutdown_drain_attempt_for_test(&self) {
        let tx = self
            .shutdown_drain_attempt_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn install_missing_lifecycle_leave_test_gate(
        &self,
    ) -> Arc<MissingLifecycleLeaveTestGate> {
        let gate = Arc::new(MissingLifecycleLeaveTestGate::default());
        *self
            .missing_lifecycle_leave_test_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&gate));
        gate
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn install_moderation_eviction_test_gate(&self) -> Arc<ModerationEvictionTestGate> {
        let gate = Arc::new(ModerationEvictionTestGate::default());
        *self
            .moderation_eviction_test_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&gate));
        gate
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn install_moderation_lifecycle_test_gate(
        &self,
    ) -> Arc<ModerationLifecycleTestGate> {
        let gate = Arc::new(ModerationLifecycleTestGate::default());
        *self
            .moderation_lifecycle_test_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&gate));
        gate
    }

    #[cfg(test)]
    async fn pause_after_moderation_authority_lock_for_test(&self) {
        let gate = self
            .moderation_lifecycle_test_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(gate) = gate {
            gate.acquired_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            gate.acquired.notify_one();
            gate.release
                .acquire()
                .await
                .expect("test gate remains open")
                .forget();
        }
    }

    #[cfg(test)]
    async fn pause_after_moderation_resolve_for_test(&self) {
        let gate = self
            .moderation_eviction_test_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(gate) = gate {
            gate.resolved.notify_one();
            gate.release_resolved.notified().await;
        }
    }

    #[cfg(test)]
    async fn pause_after_moderation_route_for_test(&self) {
        let gate = self
            .moderation_eviction_test_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(gate) = gate {
            gate.routed.notify_one();
            gate.release_routed.notified().await;
        }
    }

    #[cfg(test)]
    async fn pause_after_reconnect_registration_for_test(&self) {
        let gate = self
            .reconnect_teardown_test_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(gate) = gate {
            gate.armed.notify_one();
            gate.release.notified().await;
        }
    }

    #[cfg(test)]
    async fn pause_after_missing_lifecycle_leave_for_test(&self) {
        let gate = self
            .missing_lifecycle_leave_test_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(gate) = gate {
            gate.checked.notify_one();
            gate.release.notified().await;
        }
    }

    pub(crate) fn should_retain_room_publication_snapshot(&self) -> bool {
        #[cfg(test)]
        {
            !self
                .fail_retain_room_publication_snapshot
                .load(std::sync::atomic::Ordering::Acquire)
        }
        #[cfg(not(test))]
        {
            true
        }
    }

    pub fn instance_id(&self) -> Uuid {
        self.instance_id
    }

    /// Get server configuration
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// Access zero-trust / token binding settings.
    pub fn token_binding_config(&self) -> &crate::config::TokenBindingConfig {
        &self.transport_security.token_binding
    }

    pub fn protocol_config(&self) -> &crate::config::ProtocolConfig {
        &self.protocol_config
    }

    /// Get server metrics
    pub fn metrics(&self) -> Arc<crate::metrics::ServerMetrics> {
        self.metrics.clone()
    }

    /// Server-wide outbound-queue posture for the metrics scrape: total
    /// queued items and the oldest resident item's enqueue instant, walked
    /// over live connections at scrape time (never maintained on the write
    /// path).
    pub fn outbound_queue_sample(&self) -> connection_manager::OutboundQueueSample {
        self.connection_manager.outbound_queue_sample()
    }

    /// Scrape-time live-state counts for the metrics endpoint: live rooms,
    /// occupants, the pending-publication lifecycle, pending reconnections,
    /// and retained replay state. `None` fields mean the backend cannot
    /// answer cheaply (recorded as an explicit absence, never a zero).
    /// Contention contract: the scrape takes short storage read locks and
    /// awaits nothing under them, so a burst of writers can delay one
    /// scrape by one lock hand-off, never the reverse.
    pub async fn live_state_sample(&self) -> LiveStateSample {
        let (rooms, replay) = tokio::join!(self.database.live_room_counts(), async {
            match &self.reconnection_manager {
                Some(manager) => Some(manager.replay_sample().await),
                None => None,
            }
        });
        LiveStateSample {
            rooms: rooms.as_ref().map(|counts| counts.rooms),
            occupants: rooms.as_ref().map(|counts| counts.occupants),
            pending_publications: rooms.map(|counts| counts.pending_publications),
            pending_reconnections: replay.as_ref().map(|sample| sample.pending_reconnections),
            replay_rooms: replay.as_ref().map(|sample| sample.replay_rooms),
            replay_events: replay.as_ref().map(|sample| sample.replay_events),
        }
    }

    /// Access the reconnection manager for integration tests or admin tooling.
    pub fn reconnection_manager(&self) -> Option<Arc<crate::reconnection::ReconnectionManager>> {
        self.reconnection_manager.clone()
    }
}

/// In-memory message coordinator: the production (single-instance) delivery
/// layer that routes server messages onto per-connection outbound queues.
///
/// Delivery contract: **a message is never silently dropped.** Each delivery
/// either enqueues the message (waiting — backpressure — for queue space when
/// the recipient is momentarily full) or, if the recipient cannot absorb a
/// single message for the whole `slow_consumer_timeout`, disconnects that
/// recipient loudly (metrics + log + close signal). Senders in the same room
/// are therefore paced to their slowest healthy recipient instead of having
/// messages vanish, and an unhealthy recipient costs the room at most one
/// timeout window before being evicted.
pub struct InMemoryMessageCoordinator {
    local_clients: Arc<RwLock<HashMap<PlayerId, ClientDeliveryHandle>>>,
    #[cfg(all(test, signal_fish_repository_tests))]
    socket_reply_route_wait: tokio::sync::Notify,
    room_players: Arc<RwLock<HashMap<RoomId, HashSet<PlayerId>>>>,
    // Each identity has one route. Read under its player gate; update with room_players.
    player_rooms: Arc<StdMutex<HashMap<PlayerId, RoomId>>>,
    // Broadcast recipients with no seated role. Access follows the routing
    // gate and room_players lock so publication and role are one transition.
    spectator_routes: Arc<StdMutex<HashSet<PlayerId>>>,
    #[cfg(test)]
    spectator_route_reads: AtomicU32,
    room_routing_gates: RoutingGateRegistry,
    player_routing_gates: RoutingGateRegistry,
    relay_order_gates: RoutingGateRegistry,
    metrics: Arc<crate::metrics::ServerMetrics>,
    slow_consumer_timeout: Duration,
    room_event_sequencer: Arc<RoomEventSequencer>,
    // Exact publications have no external drain signal. Keep this unchanged
    // sender alive so each call can subscribe without building a new channel.
    publication_drain: watch::Sender<bool>,
    #[cfg(test)]
    fail_room_transactions: AtomicBool,
    #[cfg(test)]
    fail_next_routed_player_pair: AtomicBool,
    #[cfg(test)]
    routing_changed_injections: AtomicU32,
    #[cfg(all(test, signal_fish_repository_tests))]
    initial_commit_pause: StdMutex<Option<InitialCommitPause>>,
    #[allow(dead_code)]
    instance_id: Uuid,
}

/// One-shot pause for the next initial transition's pre-commit check (`test`).
#[cfg(all(test, signal_fish_repository_tests))]
type InitialCommitPause = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

/// Stable keyed routing fence used to contain recipient-map exclusion to one
/// room (or one player identity) while an exact publication awaits.
///
/// The directory stores weak entries so inactive rooms and players do not
/// accumulate. Owned guards retain the gate identity until they release the
/// lock; pointer-checked cleanup prevents a stale destructor from deleting a
/// replacement installed by a concurrent acquisition. The directory is a
/// sharded map (issue #2017): a lookup locks one shard, so relayed frames
/// of different players and rooms do not queue behind one server-wide lock.
#[derive(Clone, Default)]
struct RoutingGateRegistry {
    inner: Arc<RoutingGateRegistryInner>,
}

struct RoutingGateRegistryInner {
    gates: DashMap<Uuid, std::sync::Weak<RoutingGate>>,
    active: StdMutex<HashMap<Uuid, Arc<RoutingGate>>>,
}

impl Default for RoutingGateRegistryInner {
    fn default() -> Self {
        Self {
            gates: DashMap::with_capacity(crate::rate_limit::SHARDED_MAP_CAPACITY),
            active: StdMutex::default(),
        }
    }
}

struct RoutingGate {
    key: Uuid,
    owner: std::sync::Weak<RoutingGateRegistryInner>,
    lock: Arc<RwLock<()>>,
    released: tokio::sync::Notify,
    /// Room gates only: the room's routes, built by a relay that holds the
    /// read side and cleared by every [`RoutingGateRegistry::write`]
    /// (issue #2017). Every route change of a room holds the room's gate for
    /// writing, so a snapshot read under the read side is the same as a read
    /// of the server-wide maps, without their locks.
    routes: StdMutex<Option<Arc<RoomRoutes>>>,
}

impl RoutingGate {
    fn new(key: Uuid, owner: std::sync::Weak<RoutingGateRegistryInner>) -> Self {
        Self {
            key,
            owner,
            lock: Arc::new(RwLock::new(())),
            released: tokio::sync::Notify::new(),
            routes: StdMutex::new(None),
        }
    }

    fn cached_routes(&self) -> Option<Arc<RoomRoutes>> {
        self.routes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn store_routes(&self, routes: &Arc<RoomRoutes>) {
        *self
            .routes
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Arc::clone(routes));
    }

    fn clear_routes(&self) {
        self.routes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
    }
}

/// One room's routed members, their delivery handles, and the members with
/// a spectator route.
#[derive(Default)]
struct RoomRoutes {
    players: HashSet<PlayerId>,
    clients: HashMap<PlayerId, ClientDeliveryHandle>,
    spectators: HashSet<PlayerId>,
}

/// One room's routes, read from the server-wide maps under their locks or
/// from the room's snapshot.
#[derive(Clone, Copy)]
struct RoomRouteView<'a> {
    players: Option<&'a HashSet<PlayerId>>,
    clients: &'a HashMap<PlayerId, ClientDeliveryHandle>,
    /// `None` reads the server-wide spectator routes.
    spectators: Option<&'a HashSet<PlayerId>>,
}

impl<'a> RoomRouteView<'a> {
    fn shared(
        room_players: &'a HashMap<RoomId, HashSet<PlayerId>>,
        clients: &'a HashMap<PlayerId, ClientDeliveryHandle>,
        room_id: &RoomId,
    ) -> Self {
        Self {
            players: room_players.get(room_id),
            clients,
            spectators: None,
        }
    }

    fn snapshot(routes: &'a RoomRoutes) -> Self {
        Self {
            players: Some(&routes.players),
            clients: &routes.clients,
            spectators: Some(&routes.spectators),
        }
    }
}

struct RoutingReadGuard {
    _guard: OwnedRwLockReadGuard<()>,
    _gate: Arc<RoutingGate>,
}

type RoomDeliveryReadGuards<'a> = (
    RoutingReadGuard,
    tokio::sync::RwLockReadGuard<'a, HashMap<RoomId, HashSet<PlayerId>>>,
    tokio::sync::RwLockReadGuard<'a, HashMap<PlayerId, ClientDeliveryHandle>>,
);

struct RoutingWriteGuard {
    guard: Option<OwnedRwLockWriteGuard<()>>,
    _gate: Arc<RoutingGate>,
}

struct RelayOrderGuard(RoutingWriteGuard);

impl Drop for RelayOrderGuard {
    fn drop(&mut self) {
        drop(self.0.guard.take());
        self.0._gate.released.notify_waiters();
    }
}

struct PlayerRoutingWriteGuards {
    _player: RoutingWriteGuard,
    _rooms: [Option<RoutingWriteGuard>; 2],
}

impl RoutingGateRegistry {
    fn gate(&self, key: Uuid) -> Arc<RoutingGate> {
        // Fast path: a live gate under a shared shard lock.
        let live = self
            .inner
            .gates
            .get(&key)
            .and_then(|gate| std::sync::Weak::upgrade(&gate));
        if let Some(gate) = live {
            return gate;
        }

        // The entry holds the shard's write lock, so two concurrent misses
        // install one gate. Only a dead `Weak` is replaced here; dropping it
        // runs no `RoutingGate` destructor, so this never re-enters the map.
        let mut entry = self.inner.gates.entry(key).or_default();
        if let Some(gate) = entry.upgrade() {
            return gate;
        }
        let gate = Arc::new(RoutingGate::new(key, Arc::downgrade(&self.inner)));
        *entry = Arc::downgrade(&gate);
        gate
    }

    async fn read(&self, key: Uuid) -> RoutingReadGuard {
        let gate = self.gate(key);
        let guard = Arc::clone(&gate.lock).read_owned().await;
        RoutingReadGuard {
            _guard: guard,
            _gate: gate,
        }
    }

    fn try_read(&self, key: Uuid) -> Option<RoutingReadGuard> {
        let gate = self.gate(key);
        let guard = Arc::clone(&gate.lock).try_read_owned().ok()?;
        Some(RoutingReadGuard {
            _guard: guard,
            _gate: gate,
        })
    }

    fn try_write(&self, key: Uuid) -> Option<RelayOrderGuard> {
        let gate = self.gate(key);
        let guard = Arc::clone(&gate.lock).try_write_owned().ok()?;
        Some(RelayOrderGuard(RoutingWriteGuard {
            guard: Some(guard),
            _gate: gate,
        }))
    }

    /// Take the gate for writing. A room's routes change only under this
    /// guard, so it clears the room's route snapshot.
    async fn write(&self, key: Uuid) -> RoutingWriteGuard {
        let gate = self.gate(key);
        let guard = Arc::clone(&gate.lock).write_owned().await;
        gate.clear_routes();
        RoutingWriteGuard {
            guard: Some(guard),
            _gate: gate,
        }
    }

    fn mark_active(&self, gate: &Arc<RoutingGate>) {
        self.inner
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(gate.key, Arc::clone(gate));
    }

    fn mark_inactive(&self, key: Uuid) {
        self.inner
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&key);
    }
}

impl Drop for RoutingGate {
    fn drop(&mut self) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        owner
            .gates
            .remove_if(&self.key, |_, gate| std::ptr::eq(gate.as_ptr(), self));
    }
}

trait DeliveryCancellation: Send {
    fn is_canceled(&self) -> bool;
    fn changed(&mut self) -> impl Future<Output = Result<(), watch::error::RecvError>> + Send + '_;
}

impl DeliveryCancellation for watch::Receiver<bool> {
    fn is_canceled(&self) -> bool {
        *self.borrow()
    }

    fn changed(&mut self) -> impl Future<Output = Result<(), watch::error::RecvError>> + Send + '_ {
        watch::Receiver::changed(self)
    }
}

impl DeliveryCancellation for Option<ConnectionCloseSignal> {
    fn is_canceled(&self) -> bool {
        self.as_ref()
            .is_some_and(|close| close.requested_reason().is_some())
    }

    fn changed(&mut self) -> impl Future<Output = Result<(), watch::error::RecvError>> + Send + '_ {
        use futures_util::future::Either;
        match self {
            // Only a full queue needs a watch future. Keep its storage out
            // of each healthy send in a transport report fan-out.
            Some(close) => Either::Left(Box::pin(async move {
                let _ = close.subscribe().closed().await;
                Ok(())
            })),
            None => Either::Right(std::future::pending()),
        }
    }
}

enum ConditionalDeliveryReservation {
    Reserved {
        player_id: PlayerId,
        sender: DeliverySender,
        permit: DeliveryPermit,
        stats: Option<Arc<ConnectionDeliveryStats>>,
        backpressured: bool,
        accounting: ConditionalPermitAccounting,
    },
    ChannelClosed {
        player_id: PlayerId,
        sender: DeliverySender,
    },
    SlowConsumer {
        player_id: PlayerId,
        sender: DeliverySender,
    },
    Canceled,
}

impl ConditionalDeliveryReservation {
    fn routed_player(&self) -> Option<PlayerId> {
        match self {
            Self::Reserved { player_id, .. } | Self::ChannelClosed { player_id, .. } => {
                Some(*player_id)
            }
            Self::SlowConsumer { .. } | Self::Canceled => None,
        }
    }
}

enum RoomBatchReservation {
    Reserved {
        player_id: PlayerId,
        sender: DeliverySender,
        permits: [Option<DeliveryPermit>; 2],
        metrics: Arc<ServerMetrics>,
        stats: Option<Arc<ConnectionDeliveryStats>>,
    },
    ChannelClosed {
        player_id: PlayerId,
        sender: DeliverySender,
    },
    SlowConsumer {
        player_id: PlayerId,
        sender: DeliverySender,
    },
    Canceled,
}

impl RoomBatchReservation {
    fn reserved_player(&self) -> Option<PlayerId> {
        match self {
            Self::Reserved { player_id, .. } => Some(*player_id),
            Self::ChannelClosed { .. } | Self::SlowConsumer { .. } | Self::Canceled => None,
        }
    }
}

impl Drop for RoomBatchReservation {
    fn drop(&mut self) {
        if let Self::Reserved {
            player_id,
            permits,
            metrics,
            ..
        } = self
        {
            for _ in permits.iter().flatten() {
                metrics.increment_websocket_deliveries_canceled();
                tracing::debug!(%player_id, "Room transaction reservation released without delivery");
            }
        }
    }
}

/// Own a conditional permit's terminal accounting until transfer or commit.
struct ConditionalPermitAccounting {
    metrics: Option<Arc<ServerMetrics>>,
}

impl ConditionalPermitAccounting {
    fn new(metrics: &Arc<ServerMetrics>) -> Self {
        Self {
            metrics: Some(Arc::clone(metrics)),
        }
    }

    fn defuse(&mut self) {
        self.metrics = None;
    }
}

impl Drop for ConditionalPermitAccounting {
    fn drop(&mut self) {
        if let Some(metrics) = &self.metrics {
            metrics.increment_websocket_deliveries_canceled();
        }
    }
}

/// Drop accounting for one acquired control-frame permit.
///
/// Armed the moment the reservation yields its permit and defused when the
/// commit resolves the attempt. Every other exit — baseline build error,
/// drain-gated commit refusal, or an unwind between the two — releases the
/// permit through this guard, so no acquired frame is released
/// without its cancellation accounting.
struct ReservedDeliveryAccounting<'a> {
    metrics: &'a ServerMetrics,
    player_id: PlayerId,
    armed: bool,
}

impl ReservedDeliveryAccounting<'_> {
    fn defuse(&mut self) {
        self.armed = false;
    }
}

impl Drop for ReservedDeliveryAccounting<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.metrics.increment_websocket_deliveries_canceled();
        tracing::debug!(
            %self.player_id,
            "Control reservation released without delivery"
        );
    }
}

/// Cancellation guard for one parked conditional-delivery wait.
///
/// Every select arm inside a parked wait resolves the attempt (enqueued,
/// canceled, channel-closed, or loud slow-consumer close); the one exit no arm
/// controls is the owning future being *cancelled* mid-await. While armed,
/// dropping this guard resolves that cancelled attempt as an accounted drop —
/// pairing the recipient's queue ledger when the offered payload carries a
/// delivery class — mirroring
/// [`crate::coordination::BackpressuredDelivery`]'s drop accounting (#417).
/// A cancelled wait is not the recipient's fault, so no close is requested.
struct ParkedWaitAccounting<'a> {
    metrics: &'a ServerMetrics,
    /// Cheap `Arc` clone of the per-connection delivery stats: some wait
    /// futures legitimately move their own copy into a reservation outcome,
    /// so the guard cannot hold a shared borrow across the park.
    stats: Option<Arc<ConnectionDeliveryStats>>,
    sender: &'a DeliverySender,
    class: Option<crate::protocol::DeliveryClass>,
    armed: bool,
}

impl ParkedWaitAccounting<'_> {
    fn defuse(mut self) {
        self.armed = false;
    }
}

impl Drop for ParkedWaitAccounting<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(class) = self.class {
            // Pair the per-class ledger counters (attempted + abandoned): the
            // parked item was never enqueued, so the exported conservation
            // identity requires both halves.
            self.sender.record_cancelled_before_enqueue(class);
        }
        self.metrics.increment_websocket_messages_dropped();
        if let Some(stats) = &self.stats {
            stats
                .dropped_for_you
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

enum BorrowedBroadcastStart<'a> {
    Complete,
    Pending(Pin<Box<dyn Future<Output = ()> + Send + 'a>>),
    Unavailable,
}

enum RoutedRelayStart {
    Started(StartedDeliveries, RelayOrderGuard),
    Complete,
    OrderingBlocked(Pin<Box<dyn Future<Output = ()> + Send + 'static>>),
}

#[derive(Default)]
struct StartedDeliveries {
    // Healthy queues leave both vectors empty. Only exceptional outcomes own
    // state past the routing-guarded synchronous start phase.
    pending: Vec<crate::coordination::BackpressuredDelivery>,
    slow_consumers: Vec<(PlayerId, DeliverySender)>,
}

fn room_message_for_recipient(
    message: &Arc<ServerMessage>,
    player_id: &PlayerId,
) -> Arc<ServerMessage> {
    match message.as_ref() {
        ServerMessage::AuthorityChanged {
            authority_player, ..
        } => Arc::new(ServerMessage::AuthorityChanged {
            authority_player: *authority_player,
            you_are_authority: *authority_player == Some(*player_id),
        }),
        _ => Arc::clone(message),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayProjectionCohort {
    TextV2,
    TextV3,
    BinaryDirectV2,
    BinaryDirectV3,
    BinaryFallbackV2,
    BinaryFallbackV3,
    /// Compact frames (#2049): one encode per message serves every compact
    /// recipient of the same cohort.
    CompactText,
    CompactBinaryDirect,
    CompactBinaryFallback,
}

impl RelayProjectionCohort {
    const fn cache_bit(self) -> u16 {
        1 << self as u16
    }

    /// Binary fallback cohorts share one decoded JSON tree.
    const fn is_binary_fallback(self) -> bool {
        matches!(
            self,
            Self::BinaryFallbackV2 | Self::BinaryFallbackV3 | Self::CompactBinaryFallback
        )
    }
}

fn relay_projection_cohort(
    message: &ServerMessage,
    recipient: crate::coordination::outbound_queue::RecipientWireProfile,
) -> Option<RelayProjectionCohort> {
    let supports_v3 = recipient.v3;
    let recipient_format = recipient.format;
    let text = message.text_game_data().is_some();
    Some(match message {
        _ if text && recipient.compact => RelayProjectionCohort::CompactText,
        ServerMessage::GameDataBinary { encoding, .. } if recipient.compact => {
            if *encoding == recipient_format {
                RelayProjectionCohort::CompactBinaryDirect
            } else {
                RelayProjectionCohort::CompactBinaryFallback
            }
        }
        _ if text && supports_v3 => RelayProjectionCohort::TextV3,
        _ if text => RelayProjectionCohort::TextV2,
        // Frozen-v2 JSON, rkyv, and protobuf binary frames already own shared
        // `Bytes` and project by cloning that handle. There is no
        // serialization/decode work to reuse, so a relay-wide frame cache
        // would only add an allocation in rooms with multiple compatible
        // recipients.
        ServerMessage::GameDataBinary { encoding, .. }
            if !supports_v3
                && *encoding == recipient_format
                && matches!(
                    encoding,
                    GameDataEncoding::Json | GameDataEncoding::Rkyv | GameDataEncoding::Protobuf
                ) =>
        {
            return None;
        }
        ServerMessage::GameDataBinary { encoding, .. }
            if *encoding == recipient_format && supports_v3 =>
        {
            RelayProjectionCohort::BinaryDirectV3
        }
        ServerMessage::GameDataBinary { encoding, .. } if *encoding == recipient_format => {
            RelayProjectionCohort::BinaryDirectV2
        }
        ServerMessage::GameDataBinary { .. } if supports_v3 => {
            RelayProjectionCohort::BinaryFallbackV3
        }
        ServerMessage::GameDataBinary { .. } => RelayProjectionCohort::BinaryFallbackV2,
        _ => return None,
    })
}

fn relay_projection_summary(
    recipients: impl IntoIterator<Item = (bool, Option<RelayProjectionCohort>)>,
) -> (bool, bool) {
    let mut seen = 0u16;
    let mut saw_binary_fallback = false;
    let mut repeats = false;
    let mut all_recipients_are_classified = true;
    for (classified, cohort) in recipients {
        all_recipients_are_classified &= classified;
        let Some(cohort) = cohort else {
            continue;
        };
        let bit = cohort.cache_bit();
        repeats |= seen & bit != 0 || (cohort.is_binary_fallback() && saw_binary_fallback);
        seen |= bit;
        saw_binary_fallback |= cohort.is_binary_fallback();
    }
    (repeats, all_recipients_are_classified)
}

fn relay_projection_work_repeats(cohorts: impl IntoIterator<Item = RelayProjectionCohort>) -> bool {
    relay_projection_summary(cohorts.into_iter().map(|cohort| (true, Some(cohort)))).0
}

impl InMemoryMessageCoordinator {
    /// Enqueue portion of [`Self::broadcast_to_room_except_with_borrowed_owned_message`]:
    /// await the routing snapshot, build the message (allocating the relay
    /// stamp), and start deliveries. The backpressured finish is returned
    /// separately so a caller holding per-sender serialization gates can
    /// release them before awaiting it (issue #686).
    async fn enqueue_borrowed_owned_broadcast_after_contention(
        &self,
        room_id: &RoomId,
        except_player: &PlayerId,
        source_close: Option<&ConnectionCloseSignal>,
        build_message: &mut (dyn FnMut() -> Option<ServerMessage> + Send),
    ) -> RoutedRelayStart {
        let Some(relay_guard) = self.relay_order_gates.try_write(*except_player) else {
            return RoutedRelayStart::OrderingBlocked(self.wait_for_relay_order(*except_player));
        };
        let Some((_routing, room_players, clients)) =
            self.read_room_delivery_routes(*room_id, source_close).await
        else {
            return RoutedRelayStart::Complete;
        };
        match build_message() {
            Some(message) => {
                let started = self.start_routed_owned_deliveries(
                    RoomRouteView::shared(&room_players, &clients, room_id),
                    room_id,
                    Some(except_player),
                    message,
                );
                if started.pending.is_empty() && started.slow_consumers.is_empty() {
                    RoutedRelayStart::Complete
                } else {
                    RoutedRelayStart::Started(started, relay_guard)
                }
            }
            None => RoutedRelayStart::Complete,
        }
    }

    fn wait_for_relay_order(
        &self,
        player_id: PlayerId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        let gate = self.relay_order_gates.gate(player_id);
        Box::pin(async move {
            loop {
                let released = gate.released.notified();
                tokio::pin!(released);
                released.as_mut().enable();
                if let Ok(guard) = Arc::clone(&gate.lock).try_write_owned() {
                    drop(guard);
                    gate.released.notify_waiters();
                    return;
                }
                released.await;
            }
        })
    }

    /// Create a coordinator with default delivery policy and private metrics.
    ///
    /// Production wiring uses [`Self::with_delivery_policy`] so backpressure
    /// events surface in the server-wide metrics; this constructor remains for
    /// tests and embedders that only need routing behavior.
    pub fn new() -> Self {
        Self::with_delivery_policy(
            Duration::from_millis(crate::config::defaults::default_slow_consumer_timeout_ms()),
            Arc::new(crate::metrics::ServerMetrics::new()),
        )
    }

    /// Create a coordinator with an explicit slow-consumer timeout and shared
    /// metrics sink.
    pub fn with_delivery_policy(
        slow_consumer_timeout: Duration,
        metrics: Arc<crate::metrics::ServerMetrics>,
    ) -> Self {
        Self {
            local_clients: Arc::new(RwLock::new(HashMap::new())),
            #[cfg(all(test, signal_fish_repository_tests))]
            socket_reply_route_wait: tokio::sync::Notify::new(),
            room_players: Arc::new(RwLock::new(HashMap::new())),
            player_rooms: Arc::new(StdMutex::new(HashMap::new())),
            spectator_routes: Arc::new(StdMutex::new(HashSet::new())),
            #[cfg(test)]
            spectator_route_reads: AtomicU32::new(0),
            room_routing_gates: RoutingGateRegistry::default(),
            player_routing_gates: RoutingGateRegistry::default(),
            relay_order_gates: RoutingGateRegistry::default(),
            metrics,
            slow_consumer_timeout,
            room_event_sequencer: Arc::new(RoomEventSequencer::default()),
            publication_drain: watch::Sender::new(false),
            #[cfg(test)]
            fail_room_transactions: AtomicBool::new(false),
            #[cfg(test)]
            fail_next_routed_player_pair: AtomicBool::new(false),
            #[cfg(test)]
            routing_changed_injections: AtomicU32::new(0),
            #[cfg(all(test, signal_fish_repository_tests))]
            initial_commit_pause: StdMutex::new(None),
            instance_id: Uuid::new_v4(),
        }
    }

    /// Pause the next initial transition after its commit check and before
    /// its queue commit. The test receives `(reached, release)` channels.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn pause_next_initial_commit_for_test(
        &self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached_tx, reached_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *self
            .initial_commit_pause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((reached_tx, release_rx));
        (reached_rx, release_tx)
    }

    /// Deliver a message to many recipients concurrently, then prune every
    /// recipient flagged as a slow consumer so subsequent deliveries stop
    /// waiting on a connection that is already being torn down.
    ///
    /// Concurrency here bounds a broadcast's latency to the *slowest single
    /// recipient* rather than the sum over recipients, while per-recipient
    /// ordering is preserved because each caller awaits the whole broadcast
    /// before issuing its next message.
    async fn deliver_to_all(
        &self,
        recipients: Vec<(PlayerId, ClientDeliveryHandle)>,
        message: Arc<ServerMessage>,
        room_id: Option<RoomId>,
    ) {
        if recipients.is_empty() {
            return;
        }

        let shared_relay = relay_projection_work_repeats(
            recipients
                .iter()
                .filter_map(|(_, handle)| handle.sender.relay_projection())
                .filter_map(|recipient| relay_projection_cohort(&message, recipient)),
        )
        .then(|| {
            crate::coordination::outbound_queue::DeliveryMessage::shared_relay(Arc::clone(&message))
        });
        let started = self.start_deliveries(
            recipients
                .iter()
                .map(|(player_id, handle)| (*player_id, handle)),
            room_id,
            |player_id| {
                shared_relay.clone().unwrap_or_else(|| {
                    crate::coordination::outbound_queue::DeliveryMessage::new(
                        room_message_for_recipient(&message, player_id),
                    )
                })
            },
        );
        // `start_deliveries` clones only the handles whose full queues must
        // survive into the async wait. Release the owned routing snapshot now
        // so one backpressured recipient cannot prolong every unrelated
        // healthy recipient's connection lifetime.
        drop(recipients);
        self.finish_deliveries(started).await;
    }

    fn start_deliveries<'a>(
        &self,
        recipients: impl IntoIterator<Item = (PlayerId, &'a ClientDeliveryHandle)>,
        room_id: Option<RoomId>,
        mut delivery_for_player: impl FnMut(
            &PlayerId,
        )
            -> crate::coordination::outbound_queue::DeliveryMessage,
    ) -> StartedDeliveries {
        // The negotiated queue policy normally resolves through `try_send`.
        // Start every recipient synchronously and build async machinery only
        // for queues that are actually full. Waiting recipients still enter
        // one join_all below, so waits remain concurrent and each grace
        // deadline begins when that queue first reports `Full`.
        let mut started = StartedDeliveries::default();
        for (player_id, handle) in recipients {
            let delivery = delivery_for_player(&player_id);
            match crate::coordination::start_message_delivery_in_room(
                &self.metrics,
                self.slow_consumer_timeout,
                &player_id,
                handle,
                delivery,
                room_id,
            ) {
                crate::coordination::DeliveryStart::Complete(outcome) => {
                    if outcome == DeliveryOutcome::SlowConsumer {
                        started
                            .slow_consumers
                            .push((player_id, handle.sender.clone()));
                    }
                }
                crate::coordination::DeliveryStart::Backpressured(delivery) => {
                    started.pending.push(delivery);
                }
            }
        }
        started
    }

    /// Own admitted relay waits and cleanup before returning their observation future.
    fn finish_owned_relay_deliveries(
        &self,
        mut started: StartedDeliveries,
        relay_guard: RelayOrderGuard,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        let metrics = Arc::clone(&self.metrics);
        let clients = Arc::clone(&self.local_clients);
        let player_rooms = Arc::clone(&self.player_rooms);
        let player_gates = self.player_routing_gates.clone();
        let room_gates = self.room_routing_gates.clone();
        let completion = tokio::spawn(async move {
            let _relay_guard = relay_guard;
            let outcomes =
                futures_util::future::join_all(started.pending.into_iter().map(|delivery| {
                    crate::coordination::finish_backpressured_delivery_in_room(&metrics, delivery)
                }))
                .await;
            started.slow_consumers.extend(
                outcomes
                    .into_iter()
                    .filter(|(_, _, outcome)| *outcome == DeliveryOutcome::SlowConsumer)
                    .map(|(player, sender, _)| (player, sender)),
            );
            for (player, sender) in started.slow_consumers {
                Self::remove_owned_client_if_same_sender(
                    &clients,
                    &player_rooms,
                    &player_gates,
                    &room_gates,
                    player,
                    &sender,
                )
                .await;
            }
        });
        Box::pin(async move {
            if let Err(error) = completion.await {
                tracing::error!(%error, "Owned relay delivery failed");
            }
        })
    }

    async fn finish_deliveries(&self, mut started: StartedDeliveries) {
        if !started.pending.is_empty() {
            let outcomes =
                futures_util::future::join_all(started.pending.into_iter().map(|delivery| {
                    crate::coordination::finish_backpressured_delivery_in_room(
                        &self.metrics,
                        delivery,
                    )
                }))
                .await;
            started.slow_consumers.extend(
                outcomes
                    .into_iter()
                    .filter(|(_, _, outcome)| *outcome == DeliveryOutcome::SlowConsumer)
                    .map(|(player_id, sender, _)| (player_id, sender)),
            );
        }

        if !started.slow_consumers.is_empty() {
            // Remove immediately so senders stop paying the timeout for a
            // connection that is already closing; the connection's own
            // unregister flow performs the full cleanup (room membership,
            // reconnection window, peer notifications).
            for (player_id, attempted_sender) in &started.slow_consumers {
                self.remove_client_if_same_sender(*player_id, attempted_sender)
                    .await;
            }
        }
    }

    /// Start one exact routing snapshot without copying its recipients.
    ///
    /// The caller holds the room routing gate plus both routing-map read
    /// guards throughout this synchronous function. Any capacity wait is
    /// returned as owned state and must be awaited only after those guards are
    /// dropped.
    fn start_routed_deliveries(
        &self,
        routes: RoomRouteView<'_>,
        room_id: &RoomId,
        except_player: Option<&PlayerId>,
        message: &Arc<ServerMessage>,
    ) -> StartedDeliveries {
        let Some(players) = routes.players else {
            return StartedDeliveries::default();
        };
        let clients = routes.clients;
        let shared_relay = relay_projection_work_repeats(
            players
                .iter()
                .filter(|player_id| Some(*player_id) != except_player)
                .filter_map(|player_id| clients.get(player_id))
                .filter_map(|handle| handle.sender.relay_projection())
                .filter_map(|recipient| relay_projection_cohort(message, recipient)),
        )
        .then(|| {
            crate::coordination::outbound_queue::DeliveryMessage::shared_relay(Arc::clone(message))
        });
        self.start_routed_deliveries_with_shared(
            routes,
            room_id,
            except_player,
            message,
            shared_relay,
        )
    }

    fn start_routed_owned_deliveries(
        &self,
        routes: RoomRouteView<'_>,
        room_id: &RoomId,
        except_player: Option<&PlayerId>,
        message: ServerMessage,
    ) -> StartedDeliveries {
        let Some(players) = routes.players else {
            return StartedDeliveries::default();
        };
        let clients = routes.clients;
        if let ServerMessage::AddressedGameDataBinary { recipient, .. } = &message {
            // Routes and generation-scoped handles are captured under the
            // same locks as broadcast. No other recipient starts delivery.
            let recipient = *recipient;
            let is_spectator = match routes.spectators {
                Some(spectators) => spectators.contains(&recipient),
                None => self.is_spectator_route(&recipient),
            };
            let handle = clients.get(&recipient).filter(|_| {
                players.contains(&recipient) && Some(&recipient) != except_player && !is_spectator
            });
            let Some(handle) = handle else {
                return StartedDeliveries::default();
            };
            let delivery =
                crate::coordination::outbound_queue::DeliveryMessage::new(Arc::new(message));
            return self
                .start_deliveries([(recipient, handle)], Some(*room_id), |_| delivery.clone());
        }
        let (projection_work_repeats, all_recipients_are_classified) = relay_projection_summary(
            players
                .iter()
                .filter(|player_id| Some(*player_id) != except_player)
                .filter_map(|player_id| clients.get(player_id))
                .map(|handle| match handle.sender.relay_projection() {
                    Some(recipient) => (true, relay_projection_cohort(&message, recipient)),
                    None => (false, None),
                }),
        );

        if projection_work_repeats && all_recipients_are_classified {
            let shared_relay =
                crate::coordination::outbound_queue::DeliveryMessage::coowned_shared_relay(message);
            let recipients = players
                .iter()
                .filter(|player_id| Some(*player_id) != except_player)
                .filter_map(|player_id| clients.get(player_id).map(|handle| (*player_id, handle)));
            return self.start_deliveries(recipients, Some(*room_id), |_| shared_relay.clone());
        }

        let message = Arc::new(message);
        let shared_relay = projection_work_repeats.then(|| {
            crate::coordination::outbound_queue::DeliveryMessage::shared_relay(Arc::clone(&message))
        });
        self.start_routed_deliveries_with_shared(
            routes,
            room_id,
            except_player,
            &message,
            shared_relay,
        )
    }

    fn start_routed_deliveries_with_shared(
        &self,
        routes: RoomRouteView<'_>,
        room_id: &RoomId,
        except_player: Option<&PlayerId>,
        message: &Arc<ServerMessage>,
        shared_relay: Option<crate::coordination::outbound_queue::DeliveryMessage>,
    ) -> StartedDeliveries {
        let Some(players) = routes.players else {
            return StartedDeliveries::default();
        };
        let clients = routes.clients;
        let recipients = players
            .iter()
            .filter(|player_id| Some(*player_id) != except_player)
            .filter_map(|player_id| clients.get(player_id).map(|handle| (*player_id, handle)));
        self.start_deliveries(recipients, Some(*room_id), |player_id| {
            shared_relay.clone().unwrap_or_else(|| {
                crate::coordination::outbound_queue::DeliveryMessage::new(
                    room_message_for_recipient(message, player_id),
                )
            })
        })
    }

    /// The room's routes from its snapshot, built on the first relay after a
    /// route change (issue #2017). `routing` holds the room's gate for
    /// reading, so no route of this room changes while the snapshot is built
    /// or used. Only the build takes the server-wide maps' locks; `None`
    /// means one of them is held for writing, and the caller takes the
    /// contention path as before.
    fn room_routes(&self, routing: &RoutingReadGuard, room_id: &RoomId) -> Option<Arc<RoomRoutes>> {
        let gate = &routing._gate;
        if let Some(routes) = gate.cached_routes() {
            return Some(routes);
        }
        let room_players = self.room_players.try_read().ok()?;
        let clients = self.local_clients.try_read().ok()?;
        let routes = match room_players.get(room_id) {
            Some(players) => {
                let spectator_routes = self.read_spectator_routes();
                RoomRoutes {
                    clients: players
                        .iter()
                        .filter_map(|player| {
                            clients.get(player).map(|handle| (*player, handle.clone()))
                        })
                        .collect(),
                    spectators: players
                        .iter()
                        .filter(|player| spectator_routes.contains(player))
                        .copied()
                        .collect(),
                    players: players.clone(),
                }
            }
            None => RoomRoutes::default(),
        };
        let routes = Arc::new(routes);
        gate.store_routes(&routes);
        Some(routes)
    }

    fn try_borrowed_room_broadcast<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        build_message: &mut (dyn FnMut() -> Option<Arc<ServerMessage>> + Send),
    ) -> BorrowedBroadcastStart<'a> {
        let Some(routing) = self.room_routing_gates.try_read(*room_id) else {
            return BorrowedBroadcastStart::Unavailable;
        };
        let Some(routes) = self.room_routes(&routing, room_id) else {
            return BorrowedBroadcastStart::Unavailable;
        };
        let Some(message) = build_message() else {
            return BorrowedBroadcastStart::Complete;
        };
        let started = self.start_routed_deliveries(
            RoomRouteView::snapshot(&routes),
            room_id,
            Some(except_player),
            &message,
        );
        drop(routes);

        if started.pending.is_empty() && started.slow_consumers.is_empty() {
            BorrowedBroadcastStart::Complete
        } else {
            BorrowedBroadcastStart::Pending(Box::pin(self.finish_deliveries(started)))
        }
    }

    async fn borrowed_room_broadcast_after_contention(
        &self,
        room_id: &RoomId,
        except_player: &PlayerId,
        build_message: &mut (dyn FnMut() -> Option<Arc<ServerMessage>> + Send),
    ) {
        let _routing = self.room_routing_gates.read(*room_id).await;
        let room_players = self.room_players.read().await;
        let clients = self.local_clients.read().await;
        let started = build_message().map(|message| {
            self.start_routed_deliveries(
                RoomRouteView::shared(&room_players, &clients, room_id),
                room_id,
                Some(except_player),
                &message,
            )
        });
        drop(clients);
        drop(room_players);
        drop(_routing);
        if let Some(started) = started {
            self.finish_deliveries(started).await;
        }
    }

    fn collect_routed_recipients(
        room_players: &HashMap<RoomId, HashSet<PlayerId>>,
        clients: &HashMap<PlayerId, ClientDeliveryHandle>,
        room_id: &RoomId,
        except_player: Option<&PlayerId>,
    ) -> Vec<(PlayerId, ClientDeliveryHandle)> {
        let Some(players) = room_players.get(room_id) else {
            return Vec::new();
        };
        // Membership gives an exact upper bound. The old iterator `collect`
        // started from a filtered size hint of zero, then grew this vector one,
        // two, or three times for 2-, 8-, and 16-player rooms respectively.
        // This path runs for every relayed game-data frame, so reserve once.
        let capacity = players.len().saturating_sub(usize::from(
            except_player.is_some_and(|player_id| players.contains(player_id)),
        ));
        let mut recipients = Vec::with_capacity(capacity);
        recipients.extend(
            players
                .iter()
                .filter(|player_id| Some(*player_id) != except_player)
                .filter_map(|player_id| {
                    clients
                        .get(player_id)
                        .map(|handle| (*player_id, handle.clone()))
                }),
        );
        recipients
    }

    /// Same routing snapshot as [`Self::collect_routed_recipients`], but
    /// skipping every player in `excluded_players` (bus loopback exclusion
    /// lists; issue #581). Exclusion lists are tiny, so membership is a linear
    /// scan rather than a set build.
    fn collect_routed_recipients_excluding(
        room_players: &HashMap<RoomId, HashSet<PlayerId>>,
        clients: &HashMap<PlayerId, ClientDeliveryHandle>,
        room_id: &RoomId,
        excluded_players: &[PlayerId],
    ) -> Vec<(PlayerId, ClientDeliveryHandle)> {
        let Some(players) = room_players.get(room_id) else {
            return Vec::new();
        };
        // Only actual members reduce the bound. Duplicate or absent exclusions
        // must not under-reserve and grow this vector under both routing maps.
        let capacity = players
            .iter()
            .filter(|player_id| !excluded_players.contains(player_id))
            .count();
        let mut recipients = Vec::with_capacity(capacity);
        recipients.extend(
            players
                .iter()
                .filter(|player_id| !excluded_players.contains(player_id))
                .filter_map(|player_id| {
                    clients
                        .get(player_id)
                        .map(|handle| (*player_id, handle.clone()))
                }),
        );
        recipients
    }

    /// Snapshot the delivery handles for a room's members (optionally skipping
    /// one player) and release the room gate plus both map guards before any
    /// await on delivery, so a backpressured recipient can never stall
    /// registration or other broadcasts through held locks.
    async fn collect_room_recipients(
        &self,
        room_id: &RoomId,
        except_player: Option<&PlayerId>,
    ) -> Vec<(PlayerId, ClientDeliveryHandle)> {
        let _routing = self.room_routing_gates.read(*room_id).await;
        // Lock ordering: room_players first, then local_clients (matches
        // register/unregister to prevent ABBA deadlocks).
        let room_players = self.room_players.read().await;
        let clients = self.local_clients.read().await;
        Self::collect_routed_recipients(&room_players, &clients, room_id, except_player)
    }

    /// Snapshot the delivery handles for a room's members, skipping every
    /// player in `excluded_players`, with the same lock discipline and
    /// early-release contract as [`Self::collect_room_recipients`].
    async fn collect_room_recipients_excluding(
        &self,
        room_id: &RoomId,
        excluded_players: &[PlayerId],
    ) -> Vec<(PlayerId, ClientDeliveryHandle)> {
        let _routing = self.room_routing_gates.read(*room_id).await;
        // Lock ordering: room_players first, then local_clients (matches
        // register/unregister to prevent ABBA deadlocks).
        let room_players = self.room_players.read().await;
        let clients = self.local_clients.read().await;
        Self::collect_routed_recipients_excluding(
            &room_players,
            &clients,
            room_id,
            excluded_players,
        )
    }

    /// Broadcast to a room while skipping every listed player.
    ///
    /// The bus loopback fan-out path (issue #581): a cross-instance relay
    /// re-broadcast carries `SequencedMessage::excluded_players` so the
    /// originating sender is not echoed its own frame.
    async fn broadcast_to_room_excluding_players(
        &self,
        room_id: &RoomId,
        excluded_players: &[PlayerId],
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()> {
        let recipients = self
            .collect_room_recipients_excluding(room_id, excluded_players)
            .await;
        self.deliver_to_all(recipients, message, Some(*room_id))
            .await;
        Ok(())
    }

    /// Serialize one identity, then lock its indexed old and target rooms in UUID order.
    async fn lock_player_routing_write(
        &self,
        player_id: PlayerId,
        target_room: Option<RoomId>,
    ) -> PlayerRoutingWriteGuards {
        // Serialize one identity first, then take every affected room in UUID
        // order. The player gate closes the otherwise-disjoint empty-route
        // race where two concurrent first registrations could each lock only
        // their destination and leave the identity routed twice.
        let player = self.player_routing_gates.write(player_id).await;
        let old_room = self
            .player_rooms
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&player_id)
            .copied();
        // One identity has at most its old room and its destination. Keep both
        // keys and guards inline; UUID order still prevents opposing moves from
        // acquiring the same pair in different orders.
        let (first, second) = match (old_room, target_room) {
            (Some(old), Some(target)) if old != target => {
                if old < target {
                    (Some(old), Some(target))
                } else {
                    (Some(target), Some(old))
                }
            }
            (Some(room), _) | (_, Some(room)) => (Some(room), None),
            (None, None) => (None, None),
        };
        let first = match first {
            Some(room) => Some(self.room_routing_gates.write(room).await),
            None => None,
        };
        let second = match second {
            Some(room) => Some(self.room_routing_gates.write(room).await),
            None => None,
        };
        PlayerRoutingWriteGuards {
            _player: player,
            _rooms: [first, second],
        }
    }

    async fn remove_client_if_same_sender(
        &self,
        player_id: PlayerId,
        attempted_sender: &DeliverySender,
    ) {
        Self::remove_owned_client_if_same_sender(
            &self.local_clients,
            &self.player_rooms,
            &self.player_routing_gates,
            &self.room_routing_gates,
            player_id,
            attempted_sender,
        )
        .await;
    }

    /// Finish a committed slow-consumer eviction without holding a closing
    /// source's lifecycle or publication guard across the routing write.
    async fn prune_conditional_delivery_recipient(
        &self,
        player_id: PlayerId,
        sender: DeliverySender,
        source_close: Option<&ConnectionCloseSignal>,
    ) {
        let prune = self.remove_client_if_same_sender(player_id, &sender);
        let Some(close) = source_close else {
            prune.await;
            return;
        };
        if close.while_open(prune).await.is_some() {
            return;
        }

        // Canceling the routing wait releases its guards. The recipient was
        // already closed, so retry the queue-identity check in owned work.
        let clients = Arc::clone(&self.local_clients);
        let player_rooms = Arc::clone(&self.player_rooms);
        let player_gates = self.player_routing_gates.clone();
        let room_gates = self.room_routing_gates.clone();
        tokio::spawn(async move {
            Self::remove_owned_client_if_same_sender(
                &clients,
                &player_rooms,
                &player_gates,
                &room_gates,
                player_id,
                &sender,
            )
            .await;
        });
    }

    /// Prune one failed physical queue while preserving replacement routes.
    async fn remove_owned_client_if_same_sender(
        local_clients: &RwLock<HashMap<PlayerId, ClientDeliveryHandle>>,
        player_rooms: &StdMutex<HashMap<PlayerId, RoomId>>,
        player_gates: &RoutingGateRegistry,
        room_gates: &RoutingGateRegistry,
        player_id: PlayerId,
        attempted_sender: &DeliverySender,
    ) {
        let _player = player_gates.write(player_id).await;
        let room = player_rooms
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&player_id)
            .copied();
        let _room = match room {
            Some(room) => Some(room_gates.write(room).await),
            None => None,
        };
        let mut clients = local_clients.write().await;
        if clients
            .get(&player_id)
            .is_some_and(|current| current.sender.same_channel(attempted_sender))
        {
            clients.remove(&player_id);
        }
    }

    /// Retain routing and event identities only for rooms with published recipients.
    fn sync_active_room_gates(
        &self,
        room_players: &HashMap<RoomId, HashSet<PlayerId>>,
        routing: &PlayerRoutingWriteGuards,
    ) {
        for guard in routing._rooms.iter().flatten() {
            let room_id = guard._gate.key;
            if room_players
                .get(&room_id)
                .is_some_and(|players| !players.is_empty())
            {
                self.room_routing_gates.mark_active(&guard._gate);
                self.room_event_sequencer.mark_active(room_id);
            } else {
                self.room_routing_gates.mark_inactive(room_id);
                self.room_event_sequencer.mark_inactive(room_id);
            }
        }
    }

    /// Replace one route while its player and affected room gates are held.
    fn replace_player_room(
        &self,
        room_players: &mut HashMap<RoomId, HashSet<PlayerId>>,
        player_id: PlayerId,
        target_room: Option<RoomId>,
    ) {
        if target_room.is_some() {
            let gate = self.relay_order_gates.gate(player_id);
            self.relay_order_gates.mark_active(&gate);
        } else {
            self.relay_order_gates.mark_inactive(player_id);
        }
        let mut player_rooms = self
            .player_rooms
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if player_rooms.get(&player_id).copied() == target_room {
            return;
        }
        if let Some(previous_room) = player_rooms.remove(&player_id) {
            if let Some(players) = room_players.get_mut(&previous_room) {
                players.remove(&player_id);
                if players.is_empty() {
                    room_players.remove(&previous_room);
                }
            }
        }
        if let Some(room_id) = target_room {
            room_players.entry(room_id).or_default().insert(player_id);
            player_rooms.insert(player_id, room_id);
        }
    }

    fn record_canceled_delivery(&self, player_id: PlayerId) {
        self.metrics.increment_websocket_deliveries_canceled();
        tracing::debug!(%player_id, "Conditional delivery canceled after attempt");
    }

    /// Await `inner` under a parked-wait cancellation guard.
    ///
    /// Normal completion defuses the guard; cancelling the combined future
    /// mid-await drops it armed, resolving the attempt as an accounted drop.
    async fn account_for_cancelled_park<F>(
        &self,
        guard: ParkedWaitAccounting<'_>,
        inner: F,
    ) -> F::Output
    where
        F: std::future::Future,
    {
        let outcome = inner.await;
        guard.defuse();
        outcome
    }

    async fn reserve_initial_transition(
        &self,
        player_id: PlayerId,
        delivery: &ClientDeliveryHandle,
        mut drain: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<DeliveryPermit, DeliveryOutcome> {
        // A drain that already flipped refuses the attempt before it starts:
        // no attempt is counted and no outcome resolves.
        if drain.as_ref().is_some_and(|drain| *drain.borrow()) {
            return Err(DeliveryOutcome::Canceled);
        }
        self.metrics.increment_websocket_delivery_attempts();
        let stats = self.metrics.connection_delivery_stats(&player_id);
        let capacity_witness = match delivery.sender.try_reserve_control(None) {
            Ok(permit) => return Ok(permit),
            Err(DeliveryReserveError::Closed) => {
                self.metrics.increment_websocket_deliveries_channel_closed();
                return Err(DeliveryOutcome::ChannelClosed);
            }
            Err(DeliveryReserveError::Canceled) => {
                self.record_canceled_delivery(player_id);
                return Err(DeliveryOutcome::Canceled);
            }
            Err(DeliveryReserveError::Full(capacity_witness)) => capacity_witness,
        };

        let full_observed_at = capacity_witness
            .as_ref()
            .map(|witness| witness.full_observed_at())
            .unwrap_or_else(tokio::time::Instant::now);
        let deadline = crate::deadline::after(full_observed_at, self.slow_consumer_timeout);
        self.metrics.increment_websocket_backpressure_events();
        if let Some(stats) = &stats {
            stats
                .backpressure_events
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let reserve = delivery.sender.reserve_control(None);
        tokio::pin!(reserve);
        enum ReservationWait {
            Drain,
            Deadline(tokio::time::Instant),
            Result(Result<DeliveryPermit, DeliveryReserveError>),
        }
        let reservation = self
            .account_for_cancelled_park(
                ParkedWaitAccounting {
                    metrics: &self.metrics,
                    stats: stats.clone(),
                    sender: &delivery.sender,
                    // Control-capacity waits carry no delivery class, so the
                    // ledger pairing is skipped exactly like a parked control
                    // message; the global drop counter still resolves.
                    class: None,
                    armed: true,
                },
                async {
                    let reservation = tokio::select! {
                        // Drain completion retains cancellation precedence. The
                        // timeout branch then wins when capacity and expiry are
                        // both ready: capacity returning at or after the deadline
                        // cannot revive an expired transition, so the timer is
                        // polled ahead of the reservation.
                        biased;
                        _ = async {
                            match drain.as_mut() {
                                Some(drain) => {
                                    if !*drain.borrow() {
                                        let _ = drain.changed().await;
                                    }
                                }
                                // No drain to observe: this arm never wins.
                                None => std::future::pending::<()>().await,
                            }
                        } => ReservationWait::Drain,
                        deadline = crate::deadline::wait_until(deadline) => ReservationWait::Deadline(deadline),
                        result = &mut reserve => ReservationWait::Result(result),
                    };
                    match reservation {
                        ReservationWait::Drain => {
                            tracing::debug!(
                                %player_id,
                                "Initial transition canceled for shutdown drain"
                            );
                            self.record_canceled_delivery(player_id);
                            Err(DeliveryOutcome::Canceled)
                        }
                        ReservationWait::Result(Ok(permit)) => Ok(permit),
                        ReservationWait::Result(Err(DeliveryReserveError::Canceled)) => {
                            self.record_canceled_delivery(player_id);
                            Err(DeliveryOutcome::Canceled)
                        }
                        ReservationWait::Result(Err(
                            DeliveryReserveError::Closed | DeliveryReserveError::Full(_),
                        )) => {
                            self.metrics.increment_websocket_deliveries_channel_closed();
                            Err(DeliveryOutcome::ChannelClosed)
                        }
                        ReservationWait::Deadline(deadline) => {
                            match delivery.sender.try_reserve_control_released_before(
                                None,
                                capacity_witness.as_ref(),
                                deadline,
                            ) {
                                Ok(Some(permit)) => Ok(permit),
                                // A terminal queue state that became observable at the
                                // deadline is more specific than backpressure expiry. In
                                // particular, classified queues use `Canceled` to fence stale
                                // generations; that fence must not be rewritten as a
                                // slow-consumer disconnect merely because the timer is also
                                // ready.
                                Err(DeliveryReserveError::Canceled) => {
                                    self.record_canceled_delivery(player_id);
                                    Err(DeliveryOutcome::Canceled)
                                }
                                Err(DeliveryReserveError::Closed) => {
                                    self.metrics.increment_websocket_deliveries_channel_closed();
                                    Err(DeliveryOutcome::ChannelClosed)
                                }
                                Ok(None) | Err(DeliveryReserveError::Full(_)) => {
                                    let initiated_close =
                                        delivery.close.request_close(CloseReason::SlowConsumer);
                                    if initiated_close {
                                        self.metrics.increment_websocket_slow_consumer_disconnects();
                                    }
                                    self.metrics.increment_websocket_messages_dropped();
                                    if let Some(stats) = &stats {
                                        stats
                                            .dropped_for_you
                                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    }
                                    tracing::warn!(
                                        %player_id,
                                        timeout_ms = u64::try_from(self.slow_consumer_timeout.as_millis())
                                            .unwrap_or(u64::MAX),
                                        initiated_close,
                                        "Initial room transition queue stayed full; closing recipient"
                                    );
                                    Err(DeliveryOutcome::SlowConsumer)
                                }
                            }
                        }
                    }
                },
            )
            .await;
        reservation
    }

    fn commit_initial_transition(
        &self,
        player_id: PlayerId,
        permit: DeliveryPermit,
        message: Arc<ServerMessage>,
        close: &ConnectionCloseSignal,
    ) -> DeliveryOutcome {
        let Some(result) = close.commit_if_open(|| permit.send(message)) else {
            self.record_canceled_delivery(player_id);
            return DeliveryOutcome::Canceled;
        };
        let stats = self.metrics.connection_delivery_stats(&player_id);
        match result {
            Ok(outcome) => {
                crate::coordination::record_queue_outcome(&self.metrics, stats.as_ref(), outcome)
            }
            Err(_) => {
                self.metrics.increment_websocket_deliveries_channel_closed();
                DeliveryOutcome::ChannelClosed
            }
        }
    }

    async fn deliver_to_one_if(
        &self,
        player_id: PlayerId,
        handle: ClientDeliveryHandle,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
        mut drain: watch::Receiver<bool>,
    ) -> Option<DeliveryOutcome> {
        if *drain.borrow() || !should_send() {
            return None;
        }

        self.metrics.increment_websocket_delivery_attempts();
        let connection_stats = self.metrics.connection_delivery_stats(&player_id);
        let (message, capacity_witness) = match handle.sender.try_send(message, None) {
            Ok(outcome) => {
                return Some(crate::coordination::record_queue_outcome(
                    &self.metrics,
                    connection_stats.as_ref(),
                    outcome,
                ));
            }
            Err(DeliveryTrySendError::Closed) => {
                self.metrics.increment_websocket_deliveries_channel_closed();
                tracing::debug!(
                    %player_id,
                    "Recipient connection already closing; message unroutable"
                );
                return Some(DeliveryOutcome::ChannelClosed);
            }
            Err(DeliveryTrySendError::Full(message, capacity_witness)) => {
                (message, capacity_witness)
            }
            Err(
                DeliveryTrySendError::AccountabilityUnavailable
                | DeliveryTrySendError::InvalidMetadata,
            ) => {
                return Some(crate::coordination::fail_delivery_closed(
                    &self.metrics,
                    connection_stats.as_ref(),
                    &player_id,
                    &handle,
                    "Conditional delivery queue failed closed",
                ));
            }
        };
        let full_observed_at = capacity_witness
            .as_ref()
            .map(|witness| witness.full_observed_at())
            .unwrap_or_else(tokio::time::Instant::now);
        let deadline = crate::deadline::after(full_observed_at, self.slow_consumer_timeout);
        // Class is captured before the park so a cancelled wait can pair the
        // queue ledger exactly like the parked-delivery drop path.
        let (message, _) = message.into_parts();
        let offered_class = handle.sender.effective_data_class(&message);

        self.metrics.increment_websocket_backpressure_events();
        if let Some(stats) = &connection_stats {
            stats
                .backpressure_events
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        let reserve = handle.sender.reserve_control(None);
        tokio::pin!(reserve);
        let timeout = crate::deadline::wait_until(deadline);
        tokio::pin!(timeout);

        self.account_for_cancelled_park(
            ParkedWaitAccounting {
                metrics: &self.metrics,
                stats: connection_stats.clone(),
                sender: &handle.sender,
                class: offered_class,
                armed: true,
            },
            async {
                tokio::select! {
                    // Drain completion retains cancellation precedence. The timeout
                    // branch then wins when capacity and expiry are both ready.
                    biased;
                    changed = drain.changed() => {
                        if changed.is_ok() && *drain.borrow() {
                            tracing::debug!(%player_id, "Conditional delivery canceled for shutdown drain");
                        }
                        self.record_canceled_delivery(player_id);
                        None
                    }
                    deadline = &mut timeout => {
                        if *drain.borrow() || !should_send() {
                            self.record_canceled_delivery(player_id);
                            return None;
                        }
                        match handle.sender.try_reserve_control_released_before(
                            None,
                            capacity_witness.as_ref(),
                            deadline,
                        ) {
                            Ok(Some(permit)) =>
                            {
                                let outcome = match permit.send(message) {
                                    Ok(outcome) if outcome.enqueued => outcome,
                                    Ok(_) => {
                                        self.record_canceled_delivery(player_id);
                                        return Some(DeliveryOutcome::Canceled);
                                    }
                                    Err(_) => {
                                        self.metrics.increment_websocket_deliveries_channel_closed();
                                        return Some(DeliveryOutcome::ChannelClosed);
                                    }
                                };
                                return Some(crate::coordination::record_queue_outcome(
                                    &self.metrics,
                                    connection_stats.as_ref(),
                                    outcome,
                                ));
                            }
                            Err(DeliveryReserveError::Canceled) => {
                                self.record_canceled_delivery(player_id);
                                return Some(DeliveryOutcome::Canceled);
                            }
                            Err(DeliveryReserveError::Closed) => {
                                self.metrics.increment_websocket_deliveries_channel_closed();
                                return Some(DeliveryOutcome::ChannelClosed);
                            }
                            Ok(None) | Err(DeliveryReserveError::Full(_)) => {}
                        }
                        let initiated_close = handle.close.request_close(CloseReason::SlowConsumer);
                        if initiated_close {
                            self.metrics.increment_websocket_slow_consumer_disconnects();
                        }
                        self.metrics.increment_websocket_messages_dropped();
                        if let Some(stats) = &connection_stats {
                            stats
                                .dropped_for_you
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        tracing::warn!(
                            %player_id,
                            timeout_ms = u64::try_from(self.slow_consumer_timeout.as_millis())
                                .unwrap_or(u64::MAX),
                            initiated_close,
                            "Outbound queue full past the slow-consumer timeout; disconnecting recipient \
                             instead of silently dropping messages"
                        );
                        Some(DeliveryOutcome::SlowConsumer)
                    }
                    result = &mut reserve => match result {
                        Ok(permit) => {
                            if *drain.borrow() || !should_send() {
                                self.record_canceled_delivery(player_id);
                                return None;
                            }
                            let outcome = match permit.send(message) {
                                Ok(outcome) if outcome.enqueued => outcome,
                                Ok(_) => {
                                    self.record_canceled_delivery(player_id);
                                    return Some(DeliveryOutcome::Canceled);
                                }
                                Err(_) => {
                                    self.metrics.increment_websocket_deliveries_channel_closed();
                                    return Some(DeliveryOutcome::ChannelClosed);
                                }
                            };
                            Some(crate::coordination::record_queue_outcome(
                                &self.metrics,
                                connection_stats.as_ref(),
                                outcome,
                            ))
                        }
                        Err(DeliveryReserveError::Closed | DeliveryReserveError::Full(_)) => {
                            self.metrics.increment_websocket_deliveries_channel_closed();
                            tracing::debug!(%player_id, "Recipient connection closed while backpressured");
                            Some(DeliveryOutcome::ChannelClosed)
                        }
                        Err(DeliveryReserveError::Canceled) => {
                            self.record_canceled_delivery(player_id);
                            Some(DeliveryOutcome::Canceled)
                        }
                    },
                }
            },
        )
        .await
    }

    /// Reserve control capacity while honoring cancellation and the slow-consumer deadline.
    async fn reserve_one_if(
        &self,
        player_id: PlayerId,
        handle: ClientDeliveryHandle,
        should_send: &(dyn Fn() -> bool + Send + Sync),
        mut cancellation: impl DeliveryCancellation,
        room_id: Option<RoomId>,
        on_full: Option<&(dyn Fn() + Send + Sync)>,
    ) -> ConditionalDeliveryReservation {
        if cancellation.is_canceled() || !should_send() {
            return ConditionalDeliveryReservation::Canceled;
        }

        self.metrics.increment_websocket_delivery_attempts();
        let stats = self.metrics.connection_delivery_stats(&player_id);
        let ClientDeliveryHandle { sender, close } = handle;
        match sender.try_reserve_control(room_id) {
            Ok(permit) => ConditionalDeliveryReservation::Reserved {
                player_id,
                sender,
                permit,
                stats,
                backpressured: false,
                accounting: ConditionalPermitAccounting::new(&self.metrics),
            },
            Err(DeliveryReserveError::Closed) => {
                self.metrics.increment_websocket_deliveries_channel_closed();
                tracing::debug!(
                    %player_id,
                    "Recipient connection already closing; message unroutable"
                );
                ConditionalDeliveryReservation::ChannelClosed { player_id, sender }
            }
            Err(DeliveryReserveError::Canceled) => {
                self.record_canceled_delivery(player_id);
                ConditionalDeliveryReservation::Canceled
            }
            Err(DeliveryReserveError::Full(capacity_witness)) => {
                if let Some(on_full) = on_full {
                    on_full();
                }
                let full_observed_at = capacity_witness
                    .as_ref()
                    .map(|witness| witness.full_observed_at())
                    .unwrap_or_else(tokio::time::Instant::now);
                let deadline = crate::deadline::after(full_observed_at, self.slow_consumer_timeout);
                self.metrics.increment_websocket_backpressure_events();
                if let Some(stats) = &stats {
                    stats
                        .backpressure_events
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }

                let reserved_sender = sender.clone();
                let reserve = sender.reserve_control(room_id);
                tokio::pin!(reserve);
                let timeout = crate::deadline::wait_until(deadline);
                tokio::pin!(timeout);

                self.account_for_cancelled_park(
                    ParkedWaitAccounting {
                        metrics: &self.metrics,
                        stats: stats.clone(),
                        sender: &sender,
                        // Control-capacity reservations carry no delivery
                        // class; only the global drop counter resolves.
                        class: None,
                        armed: true,
                    },
                    async {
                        tokio::select! {
                    // Cancellation wins over expiry or capacity. Expiry
                    // then wins an exact-boundary race with returned capacity.
                    biased;
                    changed = cancellation.changed() => {
                        if changed.is_ok() && cancellation.is_canceled() {
                            tracing::debug!(%player_id, "Conditional delivery reservation canceled");
                        }
                        self.record_canceled_delivery(player_id);
                        ConditionalDeliveryReservation::Canceled
                    }
                    deadline = &mut timeout => {
                        if cancellation.is_canceled() || !should_send() {
                            self.record_canceled_delivery(player_id);
                            return ConditionalDeliveryReservation::Canceled;
                        }
                        match sender.try_reserve_control_released_before(
                            room_id,
                            capacity_witness.as_ref(),
                            deadline,
                        ) {
                            Ok(Some(permit)) =>
                            {
                                return ConditionalDeliveryReservation::Reserved {
                                    player_id,
                                    sender: reserved_sender,
                                    permit,
                                    stats,
                                    backpressured: true,
                                    accounting: ConditionalPermitAccounting::new(&self.metrics),
                                };
                            }
                            Err(DeliveryReserveError::Canceled) => {
                                self.record_canceled_delivery(player_id);
                                return ConditionalDeliveryReservation::Canceled;
                            }
                            Err(DeliveryReserveError::Closed) => {
                                self.metrics.increment_websocket_deliveries_channel_closed();
                                return ConditionalDeliveryReservation::ChannelClosed {
                                    player_id,
                                    sender: reserved_sender,
                                };
                            }
                            Ok(None) | Err(DeliveryReserveError::Full(_)) => {}
                        }
                        let initiated_close = close.request_close(CloseReason::SlowConsumer);
                        if initiated_close {
                            self.metrics.increment_websocket_slow_consumer_disconnects();
                        }
                        self.metrics.increment_websocket_messages_dropped();
                        if let Some(stats) = &stats {
                            stats
                                .dropped_for_you
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        tracing::warn!(
                            %player_id,
                            timeout_ms = u64::try_from(self.slow_consumer_timeout.as_millis())
                                .unwrap_or(u64::MAX),
                            initiated_close,
                            "Outbound queue full past the slow-consumer timeout; disconnecting recipient \
                             instead of silently dropping messages"
                        );
                        ConditionalDeliveryReservation::SlowConsumer {
                            player_id,
                            sender: reserved_sender,
                        }
                    }
                    result = &mut reserve => match result {
                        Ok(permit) => {
                            if cancellation.is_canceled() || !should_send() {
                                self.record_canceled_delivery(player_id);
                                ConditionalDeliveryReservation::Canceled
                            } else {
                                ConditionalDeliveryReservation::Reserved {
                                    player_id,
                                    sender: reserved_sender.clone(),
                                    permit,
                                    stats,
                                    backpressured: true,
                                    accounting: ConditionalPermitAccounting::new(&self.metrics),
                                }
                            }
                        }
                        Err(DeliveryReserveError::Closed | DeliveryReserveError::Full(_)) => {
                            self.metrics.increment_websocket_deliveries_channel_closed();
                            tracing::debug!(%player_id, "Recipient connection closed while backpressured");
                            ConditionalDeliveryReservation::ChannelClosed {
                                player_id,
                                sender: reserved_sender.clone(),
                            }
                        }
                        Err(DeliveryReserveError::Canceled) => {
                            self.record_canceled_delivery(player_id);
                            ConditionalDeliveryReservation::Canceled
                        }
                    },
                }
                    },
                )
                .await
            }
        }
    }

    async fn reserve_room_batch(
        &self,
        player_id: PlayerId,
        handle: ClientDeliveryHandle,
        frame_count: usize,
        should_send: &(dyn Fn() -> bool + Send + Sync),
        drain: watch::Receiver<bool>,
        room_id: RoomId,
    ) -> RoomBatchReservation {
        let mut reservation = RoomBatchReservation::Reserved {
            player_id,
            sender: handle.sender.clone(),
            permits: [None, None],
            metrics: Arc::clone(&self.metrics),
            stats: None,
        };
        if let RoomBatchReservation::Reserved { permits, stats, .. } = &mut reservation {
            for slot in permits.iter_mut().take(frame_count) {
                match self
                    .reserve_one_if(
                        player_id,
                        handle.clone(),
                        should_send,
                        drain.clone(),
                        Some(room_id),
                        None,
                    )
                    .await
                {
                    ConditionalDeliveryReservation::Reserved {
                        permit,
                        stats: reservation_stats,
                        mut accounting,
                        ..
                    } => {
                        *stats = reservation_stats;
                        *slot = Some(permit);
                        accounting.defuse();
                    }
                    ConditionalDeliveryReservation::ChannelClosed { player_id, sender } => {
                        return RoomBatchReservation::ChannelClosed { player_id, sender };
                    }
                    ConditionalDeliveryReservation::SlowConsumer { player_id, sender } => {
                        return RoomBatchReservation::SlowConsumer { player_id, sender };
                    }
                    ConditionalDeliveryReservation::Canceled => {
                        return RoomBatchReservation::Canceled;
                    }
                }
            }
        }
        reservation
    }

    /// Preserve observer precedence when a role changes during reservation.
    fn room_recipient_batch<'a>(
        player_id: &PlayerId,
        seated_messages: &'a [RoomRecipientMessages],
        observer_messages: &'a HashMap<PlayerId, RoomRecipientMessages>,
    ) -> Option<&'a RoomRecipientMessages> {
        observer_messages.get(player_id).or_else(|| {
            seated_messages
                .binary_search_by_key(player_id, |batch| batch.player_id)
                .ok()
                .and_then(|index| seated_messages.get(index))
        })
    }

    /// Match one routed channel against unique sorted reservations.
    fn batch_reservation_covers_recipient(
        reservations: &[RoomBatchReservation],
        player_id: PlayerId,
        handle: &ClientDeliveryHandle,
        reserved_player: impl FnMut(&RoomBatchReservation) -> Option<PlayerId>,
    ) -> bool {
        reservations
            .binary_search_by_key(&Some(player_id), reserved_player)
            .ok()
            .and_then(|index| reservations.get(index))
            .is_some_and(|reservation| match reservation {
                RoomBatchReservation::Reserved { sender, .. } => {
                    sender.same_channel(&handle.sender)
                }
                RoomBatchReservation::ChannelClosed { .. }
                | RoomBatchReservation::SlowConsumer { .. }
                | RoomBatchReservation::Canceled => false,
            })
    }

    /// Reserve a uniform event, validate current routes, then record and send it.
    async fn broadcast_to_room_if_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: Option<&PlayerId>,
        expected_members: Option<&[PlayerId]>,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
        drain: watch::Receiver<bool>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> anyhow::Result<bool> {
        let mut before_send = Some(before_send);
        let expected_members = expected_members.map(|members| {
            let mut members = members.to_vec();
            members.sort_unstable();
            members
        });

        loop {
            if *drain.borrow() || !should_send() {
                tracing::debug!(%room_id, ?except_player, "Conditional room broadcast skipped before replay hook");
                return Ok(false);
            }

            let recipients = self.collect_room_recipients(room_id, except_player).await;

            let mut reservations = futures_util::future::join_all(recipients.into_iter().map(
                |(player_id, handle)| {
                    self.reserve_one_if(
                        player_id,
                        handle,
                        should_send,
                        drain.clone(),
                        Some(*room_id),
                        None,
                    )
                },
            ))
            .await;
            reservations.sort_unstable_by_key(ConditionalDeliveryReservation::routed_player);

            if *drain.borrow() || !should_send() {
                tracing::debug!(%room_id, ?except_player, "Conditional room broadcast canceled before replay record");
                return Ok(false);
            }

            // A recipient can change queue generation or room scope while its
            // reservation is pending. That invalidates only this routing
            // snapshot, not the room event itself. Cancel permits already held
            // for stable peers and retry resolution; aborting here would drop a
            // valid event for every stable recipient.
            if reservations
                .iter()
                .any(|reservation| matches!(reservation, ConditionalDeliveryReservation::Canceled))
            {
                tokio::task::yield_now().await;
                continue;
            }

            let slow_consumers: Vec<(PlayerId, DeliverySender)> = reservations
                .iter()
                .filter_map(|reservation| match reservation {
                    ConditionalDeliveryReservation::SlowConsumer { player_id, sender } => {
                        Some((*player_id, sender.clone()))
                    }
                    ConditionalDeliveryReservation::Reserved { .. }
                    | ConditionalDeliveryReservation::ChannelClosed { .. }
                    | ConditionalDeliveryReservation::Canceled => None,
                })
                .collect();
            if !slow_consumers.is_empty() {
                for (player_id, attempted_sender) in &slow_consumers {
                    self.remove_client_if_same_sender(*player_id, attempted_sender)
                        .await;
                }
                continue;
            }

            let _routing = self.room_routing_gates.read(*room_id).await;
            let room_players = self.room_players.read().await;
            let clients = self.local_clients.read().await;
            let current_recipients = room_players
                .get(room_id)
                .into_iter()
                .flat_map(|players| players.iter())
                .filter(|player_id| except_player != Some(*player_id))
                .filter_map(|player_id| clients.get(player_id).map(|handle| (*player_id, handle)));

            if let Some(expected_members) = &expected_members {
                let mut current_members = 0_usize;
                let mut membership_matches = true;
                for (player_id, _) in current_recipients.clone() {
                    if !self.is_spectator_route(&player_id) {
                        current_members = current_members.saturating_add(1);
                        membership_matches &= expected_members.binary_search(&player_id).is_ok();
                    }
                }
                if current_members != expected_members.len() || !membership_matches {
                    tracing::debug!(%room_id, "Room broadcast canceled because published membership changed");
                    return Ok(false);
                }
            }

            if !Self::reservations_cover_recipients(
                &reservations,
                current_recipients,
                ConditionalDeliveryReservation::routed_player,
            ) {
                drop(clients);
                drop(room_players);
                continue;
            }

            if *drain.borrow() || !should_send() {
                tracing::debug!(%room_id, ?except_player, "Conditional room broadcast canceled before replay record");
                return Ok(false);
            }

            drop(clients);
            drop(room_players);

            // No capacity wait happens while the room-scoped routing gate is
            // held. Replay recording and permit sends remain one commit
            // relative to this room's registration fence without excluding
            // routing work in unrelated rooms.
            let Some(before_send) = before_send.take() else {
                tracing::error!(%room_id, ?except_player, "Conditional room broadcast replay hook was already consumed");
                return Ok(false);
            };
            before_send().await;

            let mut delivered = false;
            for reservation in reservations {
                match reservation {
                    ConditionalDeliveryReservation::Reserved {
                        player_id,
                        permit,
                        stats,
                        mut accounting,
                        ..
                    } => {
                        let recipient_message = room_message_for_recipient(&message, &player_id);
                        let result = permit.send(recipient_message);
                        accounting.defuse();
                        match result {
                            Ok(outcome) if outcome.enqueued => {
                                delivered = true;
                                self.metrics.increment_websocket_deliveries_enqueued();
                                if let Some(stats) = &stats {
                                    stats
                                        .sent_to_you
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                            }
                            Ok(_) => {
                                self.metrics.increment_websocket_deliveries_canceled();
                                tracing::debug!(
                                    %room_id,
                                    ?except_player,
                                    %player_id,
                                    "Conditional room broadcast permit became stale at commit"
                                );
                            }
                            Err(_) => {
                                self.metrics.increment_websocket_deliveries_channel_closed();
                            }
                        }
                    }
                    // Arrived-`ChannelClosed` reservations were already counted
                    // by `reserve_one_if` at reservation time; counting here as
                    // well would double-count the same closed-channel event.
                    ConditionalDeliveryReservation::ChannelClosed { .. } => {}
                    ConditionalDeliveryReservation::SlowConsumer { .. }
                    | ConditionalDeliveryReservation::Canceled => {
                        tracing::debug!(
                            %room_id,
                            ?except_player,
                            "Conditional room broadcast reached an invalid reservation at commit"
                        );
                        return Ok(false);
                    }
                }
            }

            return Ok(delivered);
        }
    }

    /// Match every current route to one reservation and reject extra reservations.
    fn reservations_cover_recipients<'a>(
        reservations: &[ConditionalDeliveryReservation],
        recipients: impl IntoIterator<Item = (PlayerId, &'a ClientDeliveryHandle)>,
        mut reserved_player: impl FnMut(&ConditionalDeliveryReservation) -> Option<PlayerId>,
    ) -> bool {
        let mut recipient_count = 0_usize;
        for (player_id, handle) in recipients {
            recipient_count = recipient_count.saturating_add(1);
            if !Self::conditional_reservation_covers_recipient(
                reservations,
                player_id,
                handle,
                &mut reserved_player,
            ) {
                return false;
            }
        }
        reservations.len() == recipient_count
    }

    fn conditional_reservation_covers_recipient(
        reservations: &[ConditionalDeliveryReservation],
        player_id: PlayerId,
        handle: &ClientDeliveryHandle,
        mut reserved_player: impl FnMut(&ConditionalDeliveryReservation) -> Option<PlayerId>,
    ) -> bool {
        reservations
            .binary_search_by_key(&Some(player_id), &mut reserved_player)
            .ok()
            .and_then(|index| reservations.get(index))
            .is_some_and(|reservation| match reservation {
                ConditionalDeliveryReservation::Reserved { sender, .. }
                | ConditionalDeliveryReservation::ChannelClosed { sender, .. } => {
                    sender.same_channel(&handle.sender)
                }
                ConditionalDeliveryReservation::SlowConsumer { .. }
                | ConditionalDeliveryReservation::Canceled => false,
            })
    }
}

impl InMemoryMessageCoordinator {
    /// Filter supported room sizes once while retaining an exact-sized owned roster.
    fn routed_player_snapshot(
        members: Option<&HashSet<PlayerId>>,
        is_routed: impl Fn(&PlayerId) -> bool,
    ) -> Vec<PlayerId> {
        fn collect_inline<const CAPACITY: usize>(
            members: impl Iterator<Item = PlayerId>,
        ) -> Vec<PlayerId> {
            let mut inline = [PlayerId::nil(); CAPACITY];
            let mut count = 0_usize;
            for (slot, player) in inline.iter_mut().zip(members) {
                *slot = player;
                count = count.saturating_add(1);
            }
            inline[..count].to_vec()
        }

        let Some(members) = members else {
            return Vec::new();
        };
        let routed = members.iter().copied().filter(|player| is_routed(player));
        let mut players = if members.len() <= 16 {
            collect_inline::<16>(routed)
        } else if members.len() <= usize::from(u8::MAX) {
            collect_inline::<255>(routed)
        } else {
            let mut players = Vec::with_capacity(routed.clone().count());
            players.extend(routed);
            players
        };
        players.sort_unstable();
        players
    }

    fn read_spectator_routes(&self) -> std::sync::MutexGuard<'_, HashSet<PlayerId>> {
        #[cfg(test)]
        self.spectator_route_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.spectator_routes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn is_spectator_route(&self, player_id: &PlayerId) -> bool {
        self.read_spectator_routes().contains(player_id)
    }

    fn set_spectator_route(&self, player_id: PlayerId, spectator: bool) {
        let mut routes = self
            .spectator_routes
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if spectator {
            routes.insert(player_id);
        } else {
            routes.remove(&player_id);
        }
    }

    /// Commit a fenced baseline before replacing the recipient route and its role.
    async fn register_initial_room_recipient<'a>(
        &'a self,
        spectator: bool,
        player_id: PlayerId,
        room_id: RoomId,
        delivery: ClientDeliveryHandle,
        should_commit: &'a (dyn Fn() -> bool + Send + Sync),
        commit_gate: Option<&'a StdMutex<()>>,
        drain: Option<tokio::sync::watch::Receiver<bool>>,
        build_message: crate::coordination::RoomSnapshotBuilder<'a>,
    ) -> anyhow::Result<DeliveryOutcome> {
        let mut reservation_guard = ReservedDeliveryAccounting {
            metrics: &self.metrics,
            player_id,
            armed: false,
        };
        let permit = match self
            .reserve_initial_transition(player_id, &delivery, drain)
            .await
        {
            Ok(permit) => {
                reservation_guard.armed = true;
                permit
            }
            Err(outcome) => return Ok(outcome),
        };
        let routing = self
            .lock_player_routing_write(player_id, Some(room_id))
            .await;
        // Same lock ordering and routing transition as the sync builder, but
        // the async builder itself is fenced by only this room's gate. Global
        // map guards are held only for the snapshots/updates around it.
        // Reconnect uses this to fetch replay after every older same-room
        // broadcast has either recorded or skipped its event, and before any
        // newer same-room broadcast can snapshot this restored socket as live.
        // A failed delivery can remove only the `local_clients` handle. That
        // player keeps its seat until its departure sends `PlayerLeft`, so the
        // baseline must list it, or that `PlayerLeft` names an unknown player.
        let mut seated_players: Vec<PlayerId> = {
            let room_players = self.room_players.read().await;
            room_players
                .get(&room_id)
                .into_iter()
                .flat_map(|players| players.iter().copied())
                .filter(|seated_player| !self.is_spectator_route(seated_player))
                .collect()
        };
        if !spectator && !seated_players.contains(&player_id) {
            seated_players.push(player_id);
        }
        seated_players.sort_unstable();
        let message = match build_message(seated_players).await {
            Ok(message) => message,
            // Dropping the guard here accounts the reserved attempt: the
            // baseline build failed after the capacity was reserved.
            Err(error) => return Err(error),
        };
        let outcome = {
            // Drain takes the same gate before flipping its atomic state. No
            // reconnect baseline can pass the check and queue after that flip.
            let _commit_guard = commit_gate
                .map(|gate| gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
            if !should_commit() {
                // The armed guard accounts the released reservation.
                return Ok(DeliveryOutcome::Canceled);
            }
            #[cfg(all(test, signal_fish_repository_tests))]
            {
                let pause = self
                    .initial_commit_pause
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some((reached, release)) = pause {
                    let _ = reached.send(());
                    let _ = release.recv();
                }
            }
            let outcome =
                self.commit_initial_transition(player_id, permit, message, &delivery.close);
            reservation_guard.defuse();
            outcome
        };
        if outcome == DeliveryOutcome::Delivered {
            let mut room_players = self.room_players.write().await;
            let mut clients = self.local_clients.write().await;
            self.replace_player_room(&mut room_players, player_id, Some(room_id));
            self.set_spectator_route(player_id, spectator);
            clients.insert(player_id, delivery.clone());
            self.sync_active_room_gates(&room_players, &routing);
        }

        Ok(outcome)
    }

    /// Start a targeted reply while its route is borrowed.
    fn start_targeted_delivery(
        &self,
        clients: &HashMap<PlayerId, ClientDeliveryHandle>,
        player_id: &PlayerId,
        message: &Arc<ServerMessage>,
        socket: Option<&ConnectionCloseSignal>,
    ) -> StartedDeliveries {
        let Some(handle) = clients.get(player_id) else {
            // Normal during disconnect races; nothing to deliver to.
            tracing::debug!(%player_id, "Player not registered with coordinator; message unroutable");
            return StartedDeliveries::default();
        };
        if socket.is_some_and(|close| {
            !close.same_connection(&handle.close) || close.requested_reason().is_some()
        }) {
            return StartedDeliveries::default();
        }
        self.start_deliveries(std::iter::once((*player_id, handle)), None, |recipient| {
            crate::coordination::outbound_queue::DeliveryMessage::new(room_message_for_recipient(
                message, recipient,
            ))
        })
    }

    async fn read_room_delivery_routes(
        &self,
        room_id: RoomId,
        source_close: Option<&ConnectionCloseSignal>,
    ) -> Option<RoomDeliveryReadGuards<'_>> {
        let read_routes = async {
            let routing = self.room_routing_gates.read(room_id).await;
            let room_players = self.room_players.read().await;
            let clients = self.local_clients.read().await;
            (routing, room_players, clients)
        };
        let Some(close) = source_close else {
            return Some(read_routes.await);
        };

        // Yield for cooperative scheduling before trying the locks. A budget
        // yield alone does not need to allocate a watcher for each recipient.
        tokio::task::consume_budget().await;
        if close.requested_reason().is_some() {
            return None;
        }
        let try_read_routes = || {
            Some((
                self.room_routing_gates.try_read(room_id)?,
                self.room_players.try_read().ok()?,
                self.local_clients.try_read().ok()?,
            ))
        };
        if let Some(routes) = try_read_routes() {
            return Some(routes);
        }
        close.while_open(read_routes).await
    }

    async fn send_conditional_room_message(
        &self,
        player_id: &PlayerId,
        room_id: &RoomId,
        from: Option<&PlayerId>,
        expected_close: Option<&ConnectionCloseSignal>,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> anyhow::Result<bool> {
        let (handle, source_close) = {
            let Some((_routing, room_players, clients)) = self
                .read_room_delivery_routes(*room_id, expected_close)
                .await
            else {
                return Ok(false);
            };
            let Some(members) = room_players.get(room_id) else {
                return Ok(false);
            };
            let Some(handle) = clients
                .get(player_id)
                .filter(|_| members.contains(player_id))
            else {
                return Ok(false);
            };
            let source_close = if let Some(from) = from {
                let Some(source) = clients.get(from).filter(|_| members.contains(from)) else {
                    return Ok(false);
                };
                if expected_close.is_some_and(|close| !close.same_connection(&source.close)) {
                    return Ok(false);
                }
                Some(source.close.clone())
            } else {
                None
            };
            (handle.clone(), source_close)
        };
        #[cfg(feature = "trace-validation")]
        let trace_close = handle.close.clone();
        #[cfg(feature = "trace-validation")]
        let trace_id = trace_close.begin_trace_delivery(message.as_ref());
        #[cfg(feature = "trace-validation")]
        let record_full = || {
            trace_close.record_trace(
                crate::trace_validation::DeliveryTraceAction::SendFull,
                trace_id,
                None,
            );
        };
        #[cfg(feature = "trace-validation")]
        let on_full: Option<&(dyn Fn() + Send + Sync)> = Some(&record_full);
        #[cfg(not(feature = "trace-validation"))]
        let on_full = None;
        let reservation = self
            .reserve_one_if(
                *player_id,
                handle,
                should_send,
                source_close.clone(),
                Some(*room_id),
                on_full,
            )
            .await;
        let (sender, permit, stats, backpressured, mut accounting) = match reservation {
            ConditionalDeliveryReservation::Reserved {
                sender,
                permit,
                stats,
                backpressured,
                accounting,
                ..
            } => (sender, permit, stats, backpressured, accounting),
            ConditionalDeliveryReservation::SlowConsumer { sender, .. } => {
                #[cfg(feature = "trace-validation")]
                trace_close.record_trace(
                    crate::trace_validation::DeliveryTraceAction::Unsupported,
                    trace_id,
                    Some("conditional-room-slow-consumer"),
                );
                self.prune_conditional_delivery_recipient(
                    *player_id,
                    sender,
                    source_close.as_ref(),
                )
                .await;
                return Ok(false);
            }
            ConditionalDeliveryReservation::ChannelClosed { .. }
            | ConditionalDeliveryReservation::Canceled => {
                #[cfg(feature = "trace-validation")]
                trace_close.record_trace(
                    crate::trace_validation::DeliveryTraceAction::Unsupported,
                    trace_id,
                    Some("conditional-room-canceled"),
                );
                return Ok(false);
            }
        };

        let Some((_routing, room_players, clients)) = self
            .read_room_delivery_routes(*room_id, source_close.as_ref())
            .await
        else {
            // The permit and its armed accounting guard cancel on drop.
            #[cfg(feature = "trace-validation")]
            trace_close.record_trace(
                crate::trace_validation::DeliveryTraceAction::Unsupported,
                trace_id,
                Some("conditional-room-canceled"),
            );
            return Ok(false);
        };
        let members = room_players.get(room_id);
        let recipient_matches = members.is_some_and(|players| players.contains(player_id))
            && clients
                .get(player_id)
                .is_some_and(|current| current.sender.same_channel(&sender));
        if !recipient_matches || !should_send() {
            accounting.defuse();
            self.record_canceled_delivery(*player_id);
            #[cfg(feature = "trace-validation")]
            trace_close.record_trace(
                crate::trace_validation::DeliveryTraceAction::Unsupported,
                trace_id,
                Some("conditional-room-canceled"),
            );
            return Ok(false);
        }

        accounting.defuse();
        let result = if let Some(from) = from {
            // The routing fence pins the sender's route. Keep its close
            // state pinned only for the synchronous queue commit.
            members
                .filter(|players| players.contains(from) && !self.is_spectator_route(from))
                .and_then(|_| clients.get(from))
                .filter(|source| {
                    source_close
                        .as_ref()
                        .is_some_and(|close| close.same_connection(&source.close))
                })
                .and_then(|source| source.close.commit_if_open(|| permit.send(message)))
        } else {
            Some(permit.send(message))
        };
        let delivered = match result {
            Some(Ok(outcome)) if outcome.enqueued => {
                self.metrics.increment_websocket_deliveries_enqueued();
                if let Some(stats) = &stats {
                    stats
                        .sent_to_you
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                true
            }
            Some(Ok(_)) | None => {
                self.record_canceled_delivery(*player_id);
                false
            }
            Some(Err(_)) => {
                self.metrics.increment_websocket_deliveries_channel_closed();
                false
            }
        };
        #[cfg(feature = "trace-validation")]
        trace_close.record_trace(
            if delivered {
                if backpressured {
                    crate::trace_validation::DeliveryTraceAction::ParkedEnqueue
                } else {
                    crate::trace_validation::DeliveryTraceAction::SendFast
                }
            } else {
                crate::trace_validation::DeliveryTraceAction::Unsupported
            },
            trace_id,
            (!delivered).then_some("conditional-room-enqueue-failed"),
        );
        #[cfg(not(feature = "trace-validation"))]
        let _ = backpressured;
        Ok(delivered)
    }
}

#[async_trait::async_trait]
impl MessageCoordinator for InMemoryMessageCoordinator {
    fn supports_addressed_game_data(&self) -> bool {
        true
    }

    async fn lock_room_event_mutation(&self, room_id: &RoomId) -> RoomEventMutationGuard {
        self.room_event_sequencer.lock(*room_id).await
    }

    async fn lock_room_signal(&self, room_id: &RoomId) -> crate::coordination::RoomSignalGuard {
        self.room_event_sequencer.lock_signal(*room_id).await
    }

    fn enqueue_room_event(
        &self,
        mutation_guard: RoomEventMutationGuard,
        job: RoomEventJob,
    ) -> RoomEventCompletion {
        self.room_event_sequencer.enqueue(mutation_guard, job)
    }

    #[cfg(test)]
    fn fail_next_routed_player_pair_for_test(&self) {
        self.fail_next_routed_player_pair
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    fn fail_room_transactions_for_test(&self, fail: bool) {
        self.fail_room_transactions
            .store(fail, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    fn fail_room_transactions_with_routing_changed_for_test(&self, times: u32) {
        self.routing_changed_injections
            .store(times, std::sync::atomic::Ordering::Release);
    }

    async fn send_to_player(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()> {
        let started = {
            let clients = self.local_clients.read().await;
            self.start_targeted_delivery(&clients, player_id, &message, None)
        };
        self.finish_deliveries(started).await;
        Ok(())
    }

    async fn send_to_player_on_socket(
        &self,
        player_id: &PlayerId,
        close: &ConnectionCloseSignal,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()> {
        let started = {
            let read_routes = self.local_clients.read();
            #[cfg(all(test, signal_fish_repository_tests))]
            let read_routes = async {
                tokio::pin!(read_routes);
                if let std::task::Poll::Ready(clients) = futures_util::poll!(&mut read_routes) {
                    return clients;
                }
                self.socket_reply_route_wait.notify_one();
                read_routes.await
            };
            let Some(clients) = close.while_open(read_routes).await else {
                return Ok(());
            };
            self.start_targeted_delivery(&clients, player_id, &message, Some(close))
        };
        // Once started, keep the existing delivery accounting and complete
        // route cleanup if this delivery closes a slow consumer.
        self.finish_deliveries(started).await;
        Ok(())
    }

    /// Start a room-scoped send under routing reads, then release the guards before any capacity wait.
    async fn send_to_player_in_room(
        &self,
        player_id: &PlayerId,
        room_id: &RoomId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<bool> {
        let (started, failed_sender) = {
            let _routing = self.room_routing_gates.read(*room_id).await;
            let room_players = self.room_players.read().await;
            let clients = self.local_clients.read().await;
            let Some(handle) = room_players
                .get(room_id)
                .filter(|players| players.contains(player_id))
                .and_then(|_| clients.get(player_id))
            else {
                return Ok(false);
            };
            let started = crate::coordination::start_message_delivery_in_room(
                &self.metrics,
                self.slow_consumer_timeout,
                player_id,
                handle,
                crate::coordination::outbound_queue::DeliveryMessage::new(message),
                Some(*room_id),
            );
            let failed_sender = matches!(
                started,
                crate::coordination::DeliveryStart::Complete(DeliveryOutcome::SlowConsumer)
            )
            .then(|| handle.sender.clone());
            (started, failed_sender)
        };
        // Only a full queue owns its routing handle past the synchronous
        // attempt. Release every routing guard before waiting for capacity.
        let (outcome, failed_sender) = match started {
            crate::coordination::DeliveryStart::Complete(outcome) => (outcome, failed_sender),
            crate::coordination::DeliveryStart::Backpressured(pending) => {
                let (_, sender, outcome) =
                    crate::coordination::finish_backpressured_delivery_in_room(
                        &self.metrics,
                        pending,
                    )
                    .await;
                (outcome, Some(sender))
            }
        };
        if outcome == DeliveryOutcome::SlowConsumer {
            if let Some(sender) = failed_sender {
                self.remove_client_if_same_sender(*player_id, &sender).await;
            }
        }
        Ok(outcome == DeliveryOutcome::Delivered)
    }

    async fn send_to_player_in_room_if(
        &self,
        player_id: &PlayerId,
        room_id: &RoomId,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> anyhow::Result<bool> {
        self.send_conditional_room_message(player_id, room_id, None, None, message, should_send)
            .await
    }

    fn send_to_player_in_room_from_if<'a>(
        &'a self,
        player_id: &'a PlayerId,
        room_id: &'a RoomId,
        from: &'a PlayerId,
        message: Arc<ServerMessage>,
        should_send: &'a (dyn Fn() -> bool + Send + Sync),
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<bool>> + Send + 'a>> {
        Box::pin(self.send_conditional_room_message(
            player_id,
            room_id,
            Some(from),
            None,
            message,
            should_send,
        ))
    }

    fn send_to_player_in_room_from_socket_if<'a>(
        &'a self,
        player_id: &'a PlayerId,
        room_id: &'a RoomId,
        from: &'a PlayerId,
        source_close: &'a ConnectionCloseSignal,
        message: Arc<ServerMessage>,
        should_send: &'a (dyn Fn() -> bool + Send + Sync),
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<bool>> + Send + 'a>> {
        Box::pin(self.send_conditional_room_message(
            player_id,
            room_id,
            Some(from),
            Some(source_close),
            message,
            should_send,
        ))
    }

    async fn routed_player_ids(&self, room_id: &RoomId) -> anyhow::Result<Option<Vec<PlayerId>>> {
        let _routing = self.room_routing_gates.read(*room_id).await;
        let room_players = self.room_players.read().await;
        let clients = self.local_clients.read().await;
        let spectators = self
            .spectator_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let players = Self::routed_player_snapshot(room_players.get(room_id), |player| {
            clients.contains_key(player) && !spectators.contains(player)
        });
        Ok(Some(players))
    }

    /// Retain the room routing read fence with its exact seated roster.
    async fn lease_room_routes(
        &self,
        room_id: &RoomId,
    ) -> anyhow::Result<crate::coordination::RoomRoutesLease> {
        let routing = self.room_routing_gates.read(*room_id).await;
        let room_players = self.room_players.read().await;
        let clients = self.local_clients.read().await;
        let spectators = self
            .spectator_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let player_ids = Self::routed_player_snapshot(room_players.get(room_id), |player| {
            clients.contains_key(player) && !spectators.contains(player)
        });
        Ok(crate::coordination::RoomRoutesLease::new(
            Some(player_ids),
            routing,
        ))
    }

    async fn lease_room_member_route(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
    ) -> anyhow::Result<crate::coordination::RoomMemberRouteLease> {
        let routing = self.room_routing_gates.read(*room_id).await;
        let room_players = self.room_players.read().await;
        let clients = self.local_clients.read().await;
        let routed = room_players
            .get(room_id)
            .is_some_and(|players| players.contains(player_id))
            && clients.contains_key(player_id)
            && !self.is_spectator_route(player_id);
        Ok(crate::coordination::RoomMemberRouteLease::new(
            Some(routed),
            routing,
        ))
    }

    async fn routed_player_pair(
        &self,
        room_id: &RoomId,
        first: &PlayerId,
        second: &PlayerId,
    ) -> anyhow::Result<Option<[bool; 2]>> {
        #[cfg(test)]
        if self
            .fail_next_routed_player_pair
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            anyhow::bail!("injected route-pair lookup failure");
        }
        let _routing = self.room_routing_gates.read(*room_id).await;
        let room_players = self.room_players.read().await;
        let clients = self.local_clients.read().await;
        let routed = |player_id: &PlayerId| {
            room_players
                .get(room_id)
                .is_some_and(|players| players.contains(player_id))
                && clients.contains_key(player_id)
                && !self.is_spectator_route(player_id)
        };
        Ok(Some([routed(first), routed(second)]))
    }

    /// Reserve the target queue, then commit only while seated routes and the sender match.
    async fn send_to_player_in_room_if_members(
        &self,
        player_id: &PlayerId,
        room_id: &RoomId,
        expected_members: &[PlayerId],
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<bool> {
        let handle = {
            let _routing = self.room_routing_gates.read(*room_id).await;
            let room_players = self.room_players.read().await;
            let clients = self.local_clients.read().await;
            room_players
                .get(room_id)
                .filter(|players| players.contains(player_id))
                .and_then(|_| clients.get(player_id).cloned())
        };
        let Some(handle) = handle else {
            return Ok(false);
        };

        let should_send = || true;
        let reservation = self
            .reserve_one_if(*player_id, handle, &should_send, None, Some(*room_id), None)
            .await;
        let ConditionalDeliveryReservation::Reserved {
            sender,
            permit,
            stats,
            mut accounting,
            ..
        } = reservation
        else {
            return Ok(false);
        };

        let _routing = self.room_routing_gates.read(*room_id).await;
        let room_players = self.room_players.read().await;
        let clients = self.local_clients.read().await;
        let mut expected_members = expected_members.to_vec();
        expected_members.sort_unstable();
        let mut current_members = 0_usize;
        let mut membership_matches = true;
        for routed_player in room_players
            .get(room_id)
            .into_iter()
            .flat_map(|players| players.iter())
            .filter(|routed_player| {
                clients.contains_key(routed_player) && !self.is_spectator_route(routed_player)
            })
        {
            current_members = current_members.saturating_add(1);
            membership_matches &= expected_members.binary_search(routed_player).is_ok();
        }
        let recipient_matches = clients
            .get(player_id)
            .is_some_and(|current| current.sender.same_channel(&sender));
        if current_members != expected_members.len() || !membership_matches || !recipient_matches {
            accounting.defuse();
            self.record_canceled_delivery(*player_id);
            return Ok(false);
        }

        accounting.defuse();
        let delivered = match permit.send(message) {
            Ok(outcome) if outcome.enqueued => {
                self.metrics.increment_websocket_deliveries_enqueued();
                if let Some(stats) = &stats {
                    stats
                        .sent_to_you
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                true
            }
            Ok(_) => {
                self.record_canceled_delivery(*player_id);
                false
            }
            Err(_) => {
                self.metrics.increment_websocket_deliveries_channel_closed();
                false
            }
        };
        drop(clients);
        drop(room_players);
        Ok(delivered)
    }

    async fn send_to_player_if(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
        drain: watch::Receiver<bool>,
    ) -> anyhow::Result<bool> {
        let handle = { self.local_clients.read().await.get(player_id).cloned() };
        let Some(handle) = handle else {
            tracing::debug!(%player_id, "Player not registered with coordinator; conditional message unroutable");
            return Ok(false);
        };
        let attempted_sender = handle.sender.clone();
        let outcome = self
            .deliver_to_one_if(*player_id, handle, message, should_send, drain)
            .await;
        if outcome == Some(DeliveryOutcome::SlowConsumer) {
            self.remove_client_if_same_sender(*player_id, &attempted_sender)
                .await;
        }
        Ok(outcome == Some(DeliveryOutcome::Delivered))
    }

    async fn try_send_to_player(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<bool> {
        let handle = {
            let Ok(clients) = self.local_clients.try_read() else {
                tracing::debug!(%player_id, "Farewell skipped: client routes are busy");
                return Ok(false);
            };
            clients.get(player_id).cloned()
        };
        let Some(handle) = handle else {
            tracing::debug!(%player_id, "Farewell skipped: player not registered with coordinator");
            return Ok(false);
        };
        match handle.sender.try_send(message, None) {
            Ok(outcome) => Ok(outcome.enqueued),
            Err(DeliveryTrySendError::Full(_, _)) => {
                // Advisory frame to a connection that is being closed anyway:
                // do not wait, do not escalate, do not overwrite the close
                // reason. The teardown itself is the loud signal.
                tracing::debug!(
                    %player_id,
                    "Farewell skipped: outbound queue full on a closing connection"
                );
                Ok(false)
            }
            Err(
                DeliveryTrySendError::Closed
                | DeliveryTrySendError::AccountabilityUnavailable
                | DeliveryTrySendError::InvalidMetadata,
            ) => {
                tracing::debug!(%player_id, "Farewell skipped: connection already closed");
                Ok(false)
            }
        }
    }

    async fn try_send_to_player_if(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> anyhow::Result<bool> {
        let handle = { self.local_clients.read().await.get(player_id).cloned() };
        let Some(handle) = handle else {
            tracing::debug!(%player_id, "Farewell skipped: player not registered with coordinator");
            return Ok(false);
        };
        if !should_send() {
            tracing::debug!(%player_id, "Farewell skipped: caller state changed before enqueue");
            return Ok(false);
        }
        match handle.sender.try_send(message, None) {
            Ok(outcome) => Ok(outcome.enqueued),
            Err(DeliveryTrySendError::Full(_, _)) => {
                tracing::debug!(
                    %player_id,
                    "Farewell skipped: outbound queue full on a closing connection"
                );
                Ok(false)
            }
            Err(
                DeliveryTrySendError::Closed
                | DeliveryTrySendError::AccountabilityUnavailable
                | DeliveryTrySendError::InvalidMetadata,
            ) => {
                tracing::debug!(%player_id, "Farewell skipped: connection already closed");
                Ok(false)
            }
        }
    }

    async fn broadcast_to_room(
        &self,
        room_id: &RoomId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()> {
        let recipients = self.collect_room_recipients(room_id, None).await;
        self.deliver_to_all(recipients, message, Some(*room_id))
            .await;
        Ok(())
    }

    async fn broadcast_to_room_except(
        &self,
        room_id: &RoomId,
        except_player: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()> {
        let recipients = self
            .collect_room_recipients(room_id, Some(except_player))
            .await;
        self.deliver_to_all(recipients, message, Some(*room_id))
            .await;
        Ok(())
    }

    async fn broadcast_to_room_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        message: Arc<ServerMessage>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> anyhow::Result<bool> {
        let (_drain_tx, drain_rx) = watch::channel(false);
        let should_send = || true;
        self.broadcast_to_room_if_with_hook(
            room_id,
            None,
            None,
            message,
            &should_send,
            drain_rx,
            before_send,
        )
        .await
    }

    async fn broadcast_to_room_if_members_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        expected_members: &[PlayerId],
        message: Arc<ServerMessage>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> anyhow::Result<bool> {
        let (_drain_tx, drain_rx) = watch::channel(false);
        let should_send = || true;
        self.broadcast_to_room_if_with_hook(
            room_id,
            None,
            Some(expected_members),
            message,
            &should_send,
            drain_rx,
            before_send,
        )
        .await
    }

    /// Reserve complete room batches and commit their ordered phases after exact route validation.
    async fn commit_room_messages_if_members_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        expected_members: &[PlayerId],
        recipient_messages: Vec<RoomRecipientMessages>,
        spectator_messages: Vec<Arc<ServerMessage>>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<
                    Box<dyn std::future::Future<Output = anyhow::Result<bool>> + Send + 'a>,
                > + Send
                + 'a,
        >,
        after_first_phase: Box<dyn FnOnce(usize) -> bool + Send + 'a>,
    ) -> anyhow::Result<RoomMessageTransactionOutcome> {
        #[cfg(test)]
        if self
            .fail_room_transactions
            .load(std::sync::atomic::Ordering::Acquire)
        {
            anyhow::bail!("injected room message transaction failure");
        }
        #[cfg(test)]
        {
            // Exact ticket consumption: decrement only when positive, so a
            // concurrent commit can never wrap the counter into permanent
            // routing-change injections.
            let mut current = self
                .routing_changed_injections
                .load(std::sync::atomic::Ordering::Acquire);
            while current > 0 {
                match self.routing_changed_injections.compare_exchange(
                    current,
                    current - 1,
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Acquire,
                ) {
                    Ok(_) => return Ok(RoomMessageTransactionOutcome::RoutingChanged),
                    Err(observed) => current = observed,
                }
            }
        }

        let mut expected = expected_members.to_vec();
        expected.sort_unstable();
        if expected.is_empty() || expected.windows(2).any(|pair| pair.first() == pair.get(1)) {
            anyhow::bail!("room message transaction requires unique non-empty membership");
        }

        let mut seated_messages = recipient_messages;
        seated_messages.sort_unstable_by_key(|batch| batch.player_id);
        if seated_messages.len() != expected.len()
            || seated_messages
                .iter()
                .zip(&expected)
                .any(|(batch, id)| batch.player_id != *id)
        {
            anyhow::bail!("room message batches must cover every expected member exactly once");
        }
        if spectator_messages.is_empty()
            && seated_messages
                .iter()
                .all(|batch| batch.messages.is_empty())
        {
            anyhow::bail!("room message transaction requires at least one frame");
        }
        if spectator_messages.len() > 2
            || seated_messages
                .iter()
                .any(|batch| batch.first_phase > 1 || batch.phase_count() > 2)
        {
            anyhow::bail!("room message transactions support exactly two ordered phases");
        }

        let max_phases = seated_messages
            .iter()
            .map(RoomRecipientMessages::phase_count)
            .max()
            .unwrap_or(0)
            .max(spectator_messages.len());
        let mut before_send = Some(before_send);
        let mut after_first_phase = Some(after_first_phase);
        let drain = self.publication_drain.subscribe();
        let should_send = || true;

        loop {
            let mut recipients = self.collect_room_recipients(room_id, None).await;
            let observer_messages = {
                let spectators = self.read_spectator_routes();
                recipients
                    .retain(|(id, _)| !spectators.contains(id) || !spectator_messages.is_empty());
                let mut seated_routes =
                    recipients.iter().filter(|(id, _)| !spectators.contains(id));
                if seated_routes.clone().count() != expected.len()
                    || !seated_routes.all(|(id, _)| expected.binary_search(id).is_ok())
                {
                    return Ok(RoomMessageTransactionOutcome::RoutingChanged);
                }
                let mut observer_messages = HashMap::new();
                for (id, _) in &recipients {
                    if spectators.contains(id) {
                        observer_messages.insert(
                            *id,
                            RoomRecipientMessages::in_order(*id, spectator_messages.clone()),
                        );
                    }
                }
                observer_messages
            };

            if recipients.iter().any(|(player_id, _)| {
                Self::room_recipient_batch(player_id, &seated_messages, &observer_messages)
                    .is_none()
            }) {
                anyhow::bail!("validated room transaction recipient lost its message batch");
            }
            let mut reservations = futures_util::future::join_all(recipients.into_iter().map(
                |(player_id, handle)| {
                    let frame_count = Self::room_recipient_batch(
                        &player_id,
                        &seated_messages,
                        &observer_messages,
                    )
                    .map_or(0, |batch| batch.messages.len());
                    self.reserve_room_batch(
                        player_id,
                        handle,
                        frame_count,
                        &should_send,
                        drain.clone(),
                        *room_id,
                    )
                },
            ))
            .await;

            if reservations
                .as_slice()
                .iter()
                .any(|reservation| matches!(reservation, RoomBatchReservation::Canceled))
            {
                tokio::task::yield_now().await;
                continue;
            }

            let unavailable_recipients: Vec<(PlayerId, DeliverySender)> = reservations
                .as_slice()
                .iter()
                .filter_map(|reservation| match reservation {
                    RoomBatchReservation::SlowConsumer { player_id, sender }
                    | RoomBatchReservation::ChannelClosed { player_id, sender } => {
                        Some((*player_id, sender.clone()))
                    }
                    RoomBatchReservation::Reserved { .. } | RoomBatchReservation::Canceled => None,
                })
                .collect();
            if !unavailable_recipients.is_empty() {
                for (player_id, attempted_sender) in &unavailable_recipients {
                    self.remove_client_if_same_sender(*player_id, attempted_sender)
                        .await;
                }
                continue;
            }

            reservations
                .as_mut_slice()
                .sort_unstable_by_key(RoomBatchReservation::reserved_player);
            let _routing = self.room_routing_gates.read(*room_id).await;
            let room_players = self.room_players.read().await;
            let clients = self.local_clients.read().await;
            let (current_members, current_recipients, seated_routes_match, all_routes_match) = {
                let spectators = self.read_spectator_routes();
                let mut current_members = 0_usize;
                let mut current_recipients = 0_usize;
                let mut seated_routes_match = true;
                let mut all_routes_match = true;
                for (player_id, handle) in room_players
                    .get(room_id)
                    .into_iter()
                    .flat_map(|players| players.iter())
                    .filter_map(|id| clients.get(id).map(|handle| (*id, handle)))
                {
                    let spectator = spectators.contains(&player_id);
                    if spectator && spectator_messages.is_empty() {
                        continue;
                    }
                    let reserved = Self::batch_reservation_covers_recipient(
                        reservations.as_slice(),
                        player_id,
                        handle,
                        RoomBatchReservation::reserved_player,
                    );
                    current_recipients = current_recipients.saturating_add(1);
                    all_routes_match &= reserved;
                    if !spectator {
                        current_members = current_members.saturating_add(1);
                        seated_routes_match &=
                            reserved && expected.binary_search(&player_id).is_ok();
                    }
                }
                (
                    current_members,
                    current_recipients,
                    seated_routes_match,
                    all_routes_match,
                )
            };
            if current_members != expected.len() || !seated_routes_match {
                return Ok(RoomMessageTransactionOutcome::RoutingChanged);
            }
            if reservations.as_slice().len() != current_recipients || !all_routes_match {
                // Observer churn cannot invalidate a seated start or replan.
                // Release its stale reservations and resolve observers again.
                drop(clients);
                drop(room_players);
                drop(_routing);
                tokio::task::yield_now().await;
                continue;
            }

            drop(clients);
            drop(room_players);

            let Some(commit_hook) = before_send.take() else {
                anyhow::bail!("room message transaction hook was already consumed");
            };
            match commit_hook().await {
                Ok(true) => {}
                Ok(false) => {
                    return Ok(RoomMessageTransactionOutcome::HookRejected);
                }
                Err(error) => {
                    return Err(error);
                }
            }

            let mut failed_frames = 0_usize;
            for phase in 0..max_phases {
                let failed_before_phase = failed_frames;
                for reservation in reservations.as_mut_slice() {
                    let RoomBatchReservation::Reserved {
                        player_id,
                        permits,
                        stats,
                        ..
                    } = reservation
                    else {
                        tracing::error!(
                            %room_id,
                            phase,
                            "Non-reserved recipient survived final room transaction validation"
                        );
                        continue;
                    };
                    // Observer delivery is independent of seated confirmation.
                    // Its queue still accounts failures, but it cannot cancel
                    // player plan phases or degrade a seated publication.
                    let seated = !observer_messages.contains_key(player_id);
                    let Some(batch) =
                        Self::room_recipient_batch(player_id, &seated_messages, &observer_messages)
                    else {
                        let skipped = permits.iter_mut().filter_map(Option::take).count();
                        failed_frames =
                            failed_frames.saturating_add(if seated { skipped } else { 0 });
                        for _ in 0..skipped {
                            self.record_canceled_delivery(*player_id);
                        }
                        tracing::error!(
                            %room_id,
                            %player_id,
                            skipped,
                            "Validated room transaction recipient lost its message batch"
                        );
                        continue;
                    };
                    let Some(message) = batch.message_in_phase(phase) else {
                        continue;
                    };
                    // `message_in_phase` returned `Some`, so `phase` is inside
                    // this batch's phase range. The impossible fall-through arm
                    // must not record a cancellation: the still-armed guard
                    // owns the metric for any permit it leaves behind.
                    let Some(permit_index) = phase.checked_sub(batch.first_phase) else {
                        failed_frames = failed_frames.saturating_add(usize::from(seated));
                        tracing::error!(
                            %room_id,
                            %player_id,
                            phase,
                            "Room transaction phase preceded its batch origin"
                        );
                        continue;
                    };
                    let Some(permit) = permits.get_mut(permit_index).and_then(Option::take) else {
                        failed_frames = failed_frames.saturating_add(usize::from(seated));
                        self.record_canceled_delivery(*player_id);
                        tracing::error!(
                            %room_id,
                            %player_id,
                            phase,
                            "Room transaction frame lost its reserved permit"
                        );
                        continue;
                    };
                    match permit.send(Arc::clone(message)) {
                        Ok(outcome) if outcome.enqueued => {
                            self.metrics.increment_websocket_deliveries_enqueued();
                            if let Some(stats) = stats {
                                stats
                                    .sent_to_you
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                        Ok(_) => {
                            failed_frames = failed_frames.saturating_add(usize::from(seated));
                            self.record_canceled_delivery(*player_id);
                            tracing::warn!(
                                %room_id,
                                %player_id,
                                phase,
                                "Room transaction permit became stale after durable commit"
                            );
                        }
                        Err(_) => {
                            failed_frames = failed_frames.saturating_add(usize::from(seated));
                            self.metrics.increment_websocket_deliveries_channel_closed();
                            tracing::warn!(
                                %room_id,
                                %player_id,
                                phase,
                                "Room transaction recipient closed after durable commit"
                            );
                        }
                    }
                }
                if phase == 0 {
                    let continue_publication = match after_first_phase.take() {
                        Some(after_first_phase) => {
                            after_first_phase(failed_frames.saturating_sub(failed_before_phase))
                        }
                        None => {
                            tracing::error!(
                                %room_id,
                                "Room transaction state callback was already consumed"
                            );
                            false
                        }
                    };
                    if !continue_publication {
                        // The outcome field must name every unpublished frame;
                        // the still-armed guard counts their cancellation
                        // metric exactly once at drop.
                        for reservation in reservations.as_slice() {
                            let RoomBatchReservation::Reserved {
                                player_id, permits, ..
                            } = reservation
                            else {
                                continue;
                            };
                            let skipped = permits.iter().filter(|permit| permit.is_some()).count();
                            if !observer_messages.contains_key(player_id) {
                                failed_frames = failed_frames.saturating_add(skipped);
                            }
                        }
                        break;
                    }
                }
            }

            return Ok(if failed_frames == 0 {
                RoomMessageTransactionOutcome::Committed
            } else {
                RoomMessageTransactionOutcome::CommittedDegraded { failed_frames }
            });
        }
    }

    async fn broadcast_to_room_except_if_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
        drain: watch::Receiver<bool>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> anyhow::Result<bool> {
        self.broadcast_to_room_if_with_hook(
            room_id,
            Some(except_player),
            None,
            message,
            should_send,
            drain,
            before_send,
        )
        .await
    }

    async fn broadcast_to_room_except_with_message<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        build_message: Box<dyn FnOnce() -> Option<Arc<ServerMessage>> + Send + 'a>,
    ) -> anyhow::Result<()> {
        // Keep this allocation-measured compatibility handoff on the same
        // compact uncontended path as the borrowed builder. The FnOnce remains
        // available to the boxed contention path until one branch consumes it.
        let mut build_message = Some(build_message);
        let mut build_once = || build_message.take().and_then(|build| build());
        match self.try_borrowed_room_broadcast(room_id, except_player, &mut build_once) {
            BorrowedBroadcastStart::Complete => {}
            BorrowedBroadcastStart::Pending(finish) => finish.await,
            BorrowedBroadcastStart::Unavailable => {
                Box::pin(self.borrowed_room_broadcast_after_contention(
                    room_id,
                    except_player,
                    &mut build_once,
                ))
                .await;
            }
        }
        Ok(())
    }

    async fn broadcast_to_room_except_with_borrowed_message<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        build_message: &'a mut (dyn FnMut() -> Option<Arc<ServerMessage>> + Send),
    ) -> anyhow::Result<()> {
        // Keep the uncontended borrowed handoff's boxed trait future compact:
        // routing/map guards live only inside the synchronous helper. The
        // larger wait state is boxed only on actual contention, preserving the
        // checked-in allocation-byte ceiling in the healthy path.
        match self.try_borrowed_room_broadcast(room_id, except_player, build_message) {
            BorrowedBroadcastStart::Complete => {}
            BorrowedBroadcastStart::Pending(finish) => finish.await,
            BorrowedBroadcastStart::Unavailable => {
                Box::pin(self.borrowed_room_broadcast_after_contention(
                    room_id,
                    except_player,
                    build_message,
                ))
                .await;
            }
        }
        Ok(())
    }

    async fn broadcast_to_room_except_with_borrowed_owned_message<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        build_message: &'a mut (dyn FnMut() -> Option<ServerMessage> + Send),
    ) -> anyhow::Result<()> {
        loop {
            match self
                .enqueue_borrowed_owned_broadcast_after_contention(
                    room_id,
                    except_player,
                    None,
                    build_message,
                )
                .await
            {
                RoutedRelayStart::Started(started, guard) => {
                    self.finish_owned_relay_deliveries(started, guard).await;
                    return Ok(());
                }
                RoutedRelayStart::Complete => return Ok(()),
                RoutedRelayStart::OrderingBlocked(wait) => wait.await,
            }
        }
    }

    /// Gated relay contention fallback
    /// ([`MessageCoordinator::enqueue_relay_broadcast_after_contention`]):
    /// the fallback enqueue (with its routing waits) runs inside the call, so
    /// the caller's lifecycle gate covers the stamp allocation, and only the
    /// backpressured drain is left for the caller to await.
    fn enqueue_relay_broadcast_after_contention<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        build_message: &'a mut (dyn FnMut() -> Option<ServerMessage> + Send),
    ) -> Pin<Box<dyn Future<Output = RelayEnqueueOutcome<'a>> + Send + 'a>> {
        self.enqueue_relay_broadcast_after_contention_with_close(
            room_id,
            except_player,
            None,
            build_message,
        )
    }

    fn enqueue_relay_broadcast_after_contention_with_close<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        source_close: Option<&'a ConnectionCloseSignal>,
        build_message: &'a mut (dyn FnMut() -> Option<ServerMessage> + Send),
    ) -> Pin<Box<dyn Future<Output = RelayEnqueueOutcome<'a>> + Send + 'a>> {
        let room_id = *room_id;
        let except_player = *except_player;
        Box::pin(async move {
            match self
                .enqueue_borrowed_owned_broadcast_after_contention(
                    &room_id,
                    &except_player,
                    source_close,
                    build_message,
                )
                .await
            {
                RoutedRelayStart::Started(started, relay_guard) => {
                    let completion = self.finish_owned_relay_deliveries(started, relay_guard);
                    RelayEnqueueOutcome::AwaitFinish(Box::pin(async move {
                        completion.await;
                        Ok(())
                    }))
                }
                RoutedRelayStart::Complete => RelayEnqueueOutcome::Finished(Ok(())),
                RoutedRelayStart::OrderingBlocked(wait) => {
                    RelayEnqueueOutcome::OrderingBlocked(wait)
                }
            }
        })
    }

    fn try_broadcast_to_room_except_with_borrowed_owned_message<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        build_message: &mut (dyn FnMut() -> Option<ServerMessage> + Send),
    ) -> ImmediateGameDataBroadcast<'a> {
        let Some(relay_guard) = self.relay_order_gates.try_write(*except_player) else {
            return ImmediateGameDataBroadcast::OrderingBlocked(
                self.wait_for_relay_order(*except_player),
            );
        };
        let Some(routing) = self.room_routing_gates.try_read(*room_id) else {
            return ImmediateGameDataBroadcast::Unavailable;
        };
        let Some(routes) = self.room_routes(&routing, room_id) else {
            return ImmediateGameDataBroadcast::Unavailable;
        };
        let Some(message) = build_message() else {
            return ImmediateGameDataBroadcast::Complete;
        };
        let started = self.start_routed_owned_deliveries(
            RoomRouteView::snapshot(&routes),
            room_id,
            Some(except_player),
            message,
        );
        drop(routes);

        if started.pending.is_empty() && started.slow_consumers.is_empty() {
            ImmediateGameDataBroadcast::Complete
        } else {
            ImmediateGameDataBroadcast::Pending(
                self.finish_owned_relay_deliveries(started, relay_guard),
            )
        }
    }

    /// Replace the socket route while holding its player and affected room gates.
    async fn register_local_client(
        &self,
        player_id: PlayerId,
        room_id: Option<RoomId>,
        delivery: ClientDeliveryHandle,
    ) -> anyhow::Result<()> {
        let routing = self.lock_player_routing_write(player_id, room_id).await;
        // Lock ordering: room_players first, then local_clients. Registration
        // replaces the player's routing scope, including `None` on leave; merely
        // updating the sender map would retain a stale old-room recipient.
        let mut room_players = self.room_players.write().await;
        self.replace_player_room(&mut room_players, player_id, room_id);
        let mut clients = self.local_clients.write().await;
        self.set_spectator_route(player_id, false);
        clients.insert(player_id, delivery);
        self.sync_active_room_gates(&room_players, &routing);
        Ok(())
    }

    /// Fence the terminal relay tail and preserve any newer route in another room.
    async fn unroute_local_client_with_tail<'a>(
        &'a self,
        player_id: PlayerId,
        room_id: RoomId,
        clear_assignment: Box<dyn FnOnce() -> Option<(ClientDeliveryHandle, u32, u64)> + Send + 'a>,
    ) -> anyhow::Result<Option<(u32, u64)>> {
        let routing = self
            .lock_player_routing_write(player_id, Some(room_id))
            .await;
        // Relay broadcasts hold the read side of these locks while allocating
        // the sender stamp and snapshotting recipients. Taking both write
        // locks makes the captured tail and route removal one indivisible
        // boundary: every old-room stamp is <= `final_seq`, and none can be
        // allocated after the member becomes unroutable.
        let mut room_players = self.room_players.write().await;
        let mut clients = self.local_clients.write().await;
        let cleared = clear_assignment();

        let was_routed = room_players
            .get(&room_id)
            .is_some_and(|players| players.contains(&player_id));
        let terminal_tail = if let Some((delivery, epoch, final_seq)) = cleared {
            self.replace_player_room(&mut room_players, player_id, None);
            self.set_spectator_route(player_id, false);
            clients.insert(player_id, delivery);
            Some((epoch, final_seq))
        } else {
            // A stale terminal event may target an old room after this player
            // has joined another. The assignment check leaves that live room
            // untouched, so preserve its route and delivery handle too.
            let current_room = self
                .player_rooms
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&player_id)
                .copied();
            if current_room == Some(room_id) {
                self.replace_player_room(&mut room_players, player_id, None);
            }
            // No terminal tail also covers a live connection that has
            // returned to the roomless lobby. Its direct response route stays
            // valid until explicit client unregister.
            None
        };
        self.sync_active_room_gates(&room_players, &routing);
        if !was_routed {
            tracing::debug!(%player_id, %room_id, "Player route was already absent at terminal watermark capture");
        }
        Ok(terminal_tail)
    }

    /// Publish the initial frame before making the replacement socket routable.
    async fn register_local_client_with_initial_message<'a>(
        &'a self,
        player_id: PlayerId,
        room_id: RoomId,
        delivery: ClientDeliveryHandle,
        build_message: Box<dyn FnOnce() -> Arc<ServerMessage> + Send + 'a>,
    ) -> anyhow::Result<DeliveryOutcome> {
        let permit = match self
            .reserve_initial_transition(player_id, &delivery, None)
            .await
        {
            Ok(permit) => permit,
            Err(outcome) => return Ok(outcome),
        };
        let routing = self
            .lock_player_routing_write(player_id, Some(room_id))
            .await;
        // Lock ordering matches `register_local_client` and
        // `collect_room_recipients`. While this room-scoped write gate is held,
        // broadcasts for this room cannot snapshot recipients. The reconnect
        // path uses that to:
        // (1) wait for every pre-existing broadcast snapshot to finish, (2)
        // capture the sender watermarks, (3) queue `Reconnected`, and (4)
        // register the player into the room before later broadcasts can route.
        let outcome =
            self.commit_initial_transition(player_id, permit, build_message(), &delivery.close);
        if outcome == DeliveryOutcome::Delivered {
            let mut room_players = self.room_players.write().await;
            let mut clients = self.local_clients.write().await;
            self.replace_player_room(&mut room_players, player_id, Some(room_id));
            self.set_spectator_route(player_id, false);
            clients.insert(player_id, delivery.clone());
            self.sync_active_room_gates(&room_players, &routing);
        }

        Ok(outcome)
    }

    async fn register_local_client_with_initial_message_async<'a>(
        &'a self,
        player_id: PlayerId,
        room_id: RoomId,
        delivery: ClientDeliveryHandle,
        should_commit: &'a (dyn Fn() -> bool + Send + Sync),
        commit_gate: Option<&'a StdMutex<()>>,
        drain: Option<tokio::sync::watch::Receiver<bool>>,
        build_message: crate::coordination::RoomSnapshotBuilder<'a>,
    ) -> anyhow::Result<DeliveryOutcome> {
        self.register_initial_room_recipient(
            false,
            player_id,
            room_id,
            delivery,
            should_commit,
            commit_gate,
            drain,
            build_message,
        )
        .await
    }

    async fn register_local_spectator_with_initial_message_async<'a>(
        &'a self,
        player_id: PlayerId,
        room_id: RoomId,
        delivery: ClientDeliveryHandle,
        should_commit: &'a (dyn Fn() -> bool + Send + Sync),
        commit_gate: Option<&'a StdMutex<()>>,
        drain: Option<tokio::sync::watch::Receiver<bool>>,
        build_message: crate::coordination::RoomSnapshotBuilder<'a>,
    ) -> anyhow::Result<DeliveryOutcome> {
        self.register_initial_room_recipient(
            true,
            player_id,
            room_id,
            delivery,
            should_commit,
            commit_gate,
            drain,
            build_message,
        )
        .await
    }

    /// Remove the indexed room and socket routes and release empty-room identities.
    async fn unregister_local_client(&self, player_id: &PlayerId) -> anyhow::Result<()> {
        let routing = self.lock_player_routing_write(*player_id, None).await;
        // Lock ordering: room_players first, then local_clients
        // (consistent with broadcast_to_room / broadcast_to_room_except read paths
        //  to prevent ABBA deadlocks)
        let mut room_players = self.room_players.write().await;
        self.replace_player_room(&mut room_players, *player_id, None);

        let mut clients = self.local_clients.write().await;
        self.set_spectator_route(*player_id, false);
        clients.remove(player_id);
        self.sync_active_room_gates(&room_players, &routing);

        Ok(())
    }

    async fn should_process_message(
        &self,
        _message: &crate::distributed::SequencedMessage,
    ) -> anyhow::Result<bool> {
        Ok(true)
    }

    async fn mark_message_processed(
        &self,
        _message: &crate::distributed::SequencedMessage,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn handle_bus_message(
        &self,
        message: crate::distributed::SequencedMessage,
    ) -> anyhow::Result<()> {
        match (message.target_player, message.room_id) {
            // Targeted delivery with room context must go through that room's
            // scope: server-stamped relay data classifies only with its room,
            // so the unscoped path would fail closed and loud-close an
            // innocent recipient (issue #446). Room-scoped delivery also
            // no-ops when the target has left that room.
            (Some(player_id), Some(room_id)) => self
                .send_to_player_in_room(&player_id, &room_id, Arc::new(message.message))
                .await
                .map(|_delivered| ()),
            (Some(player_id), None) => {
                self.send_to_player(&player_id, Arc::new(message.message))
                    .await
            }
            (None, Some(room_id)) => {
                // Issue #581: the loopback fan-out honors the sequenced
                // exclusion list (e.g. a relayed frame's original sender is
                // not echoed its own frame). Targeted messages keep
                // explicit-target semantics; an empty list is the plain
                // broadcast so today's loopback stays byte-identical.
                if message.excluded_players.is_empty() {
                    self.broadcast_to_room(&room_id, Arc::new(message.message))
                        .await
                } else {
                    self.broadcast_to_room_excluding_players(
                        &room_id,
                        &message.excluded_players,
                        Arc::new(message.message),
                    )
                    .await
                }
            }
            (None, None) => Ok(()),
        }
    }
}

impl Default for InMemoryMessageCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod relay_projection_cache_tests {
    use super::{
        relay_projection_cohort, relay_projection_summary, relay_projection_work_repeats,
        GameDataEncoding, InMemoryMessageCoordinator, RelayProjectionCohort::*,
    };
    use crate::coordination::outbound_queue::{DeliveryMessage, RecipientWireProfile};
    use crate::coordination::{
        finish_backpressured_delivery_in_room, start_message_delivery_in_room,
        ClientDeliveryHandle, ConnectionCloseSignal, DeliveryOutcome, DeliveryStart,
    };
    use crate::metrics::ServerMetrics;
    use crate::protocol::{PlayerId, ServerMessage};
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    fn legacy(v3: bool, format: GameDataEncoding) -> RecipientWireProfile {
        RecipientWireProfile::legacy(v3, format)
    }

    fn compact(format: GameDataEncoding) -> RecipientWireProfile {
        RecipientWireProfile::compact(format)
    }

    #[test]
    fn cache_is_created_only_when_projection_work_repeats() {
        assert!(!relay_projection_work_repeats([
            BinaryDirectV3,
            BinaryFallbackV3,
        ]));
        assert!(!relay_projection_work_repeats([TextV2, TextV3]));
        assert!(relay_projection_work_repeats([
            BinaryDirectV3,
            BinaryDirectV3,
        ]));
        assert!(relay_projection_work_repeats([
            BinaryFallbackV2,
            BinaryFallbackV3,
        ]));
        assert!(relay_projection_work_repeats([CompactText, CompactText]));
        assert!(!relay_projection_work_repeats([CompactText, TextV3]));
        assert!(relay_projection_work_repeats([
            CompactBinaryFallback,
            BinaryFallbackV3,
        ]));
        assert!(relay_projection_work_repeats([
            CompactBinaryDirect,
            CompactBinaryDirect,
        ]));

        let binary = ServerMessage::GameDataBinary {
            from_player: Uuid::nil(),
            encoding: GameDataEncoding::MessagePack,
            payload: vec![0xc1].into(),
            seq: Some(1),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        assert_eq!(
            relay_projection_cohort(&binary, legacy(true, GameDataEncoding::MessagePack)),
            Some(BinaryDirectV3)
        );
        assert_eq!(
            relay_projection_cohort(&binary, legacy(true, GameDataEncoding::Json)),
            Some(BinaryFallbackV3)
        );
        assert_eq!(
            relay_projection_cohort(&binary, compact(GameDataEncoding::MessagePack)),
            Some(CompactBinaryDirect)
        );
        assert_eq!(
            relay_projection_cohort(&binary, compact(GameDataEncoding::Json)),
            Some(CompactBinaryFallback)
        );

        for encoding in [
            GameDataEncoding::Json,
            GameDataEncoding::Rkyv,
            GameDataEncoding::Protobuf,
        ] {
            let raw_v2 = ServerMessage::GameDataBinary {
                from_player: Uuid::nil(),
                encoding,
                payload: vec![0x01].into(),
                seq: Some(1),
                epoch: Some(1),
                class: None,
                key: None,
                sender_index: None,
                codec: None,
            };
            assert_eq!(
                relay_projection_cohort(&raw_v2, legacy(false, encoding)),
                None,
                "v2 {encoding:?} raw passthrough has no reusable projection work"
            );
            assert_eq!(
                relay_projection_cohort(&raw_v2, legacy(true, encoding)),
                Some(BinaryDirectV3),
                "v3 {encoding:?} still needs its stamped MessagePack envelope cached"
            );
        }
    }

    #[test]
    fn repeated_projection_scan_still_observes_a_later_legacy_recipient() {
        let summary =
            relay_projection_summary([(true, Some(TextV3)), (true, Some(TextV3)), (false, None)]);

        assert_eq!(summary, (true, false));
    }

    fn legacy_delivery_handle(
        capacity: usize,
    ) -> (ClientDeliveryHandle, mpsc::Receiver<Arc<ServerMessage>>) {
        let (sender, receiver) = mpsc::channel(capacity);
        (
            ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            receiver,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn bulk_delivery_polls_every_full_wait_before_the_first_resolves() {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(1),
            Arc::clone(&metrics),
        ));
        let (fast, mut fast_receiver) = legacy_delivery_handle(1);
        let (first_full, mut first_full_receiver) = legacy_delivery_handle(1);
        let (second_full, mut second_full_receiver) = legacy_delivery_handle(1);
        for handle in [&first_full, &second_full] {
            handle
                .sender
                .try_send(Arc::new(ServerMessage::Pong), None)
                .expect("full-recipient prefill must fit");
        }

        let task = {
            let coordinator = Arc::clone(&coordinator);
            tokio::spawn(async move {
                coordinator
                    .deliver_to_all(
                        vec![
                            (PlayerId::from_u128(1), fast),
                            (PlayerId::from_u128(2), first_full),
                            (PlayerId::from_u128(3), second_full),
                        ],
                        Arc::new(ServerMessage::Pong),
                        None,
                    )
                    .await;
            })
        };

        for _ in 0..100 {
            if metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed)
                == 2
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed),
            2,
            "both full recipients must begin their waits concurrently"
        );
        let fast_message = fast_receiver
            .try_recv()
            .expect("fast recipient must resolve before full queues drain");
        assert!(matches!(fast_message.as_ref(), ServerMessage::Pong));
        assert_eq!(
            metrics
                .websocket_deliveries_enqueued
                .load(Ordering::Relaxed),
            1,
            "only the fast recipient has landed before either full queue drains"
        );

        second_full_receiver
            .recv()
            .await
            .expect("second prefill must be readable");
        let mut second_delivery = None;
        for _ in 0..100 {
            match second_full_receiver.try_recv() {
                Ok(delivered) => {
                    second_delivery = Some(delivered);
                    break;
                }
                Err(mpsc::error::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    panic!("second full recipient disconnected before delivery")
                }
            }
        }
        let second_delivery =
            second_delivery.expect("second full wait must progress while the first remains full");
        assert!(matches!(second_delivery.as_ref(), ServerMessage::Pong));
        assert_eq!(
            metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
            3
        );
        assert_eq!(
            metrics
                .websocket_deliveries_enqueued
                .load(Ordering::Relaxed),
            2,
            "the fast and independently drained recipients must be enqueued"
        );

        tokio::time::advance(Duration::from_millis(999)).await;
        assert!(
            !task.is_finished(),
            "the first full recipient retains the entire configured grace"
        );
        tokio::time::advance(Duration::from_millis(2)).await;
        task.await.expect("bulk delivery task must not panic");
        assert_eq!(
            metrics
                .websocket_slow_consumer_disconnects
                .load(Ordering::Relaxed),
            1,
            "the still-full recipient must time out at the shared deadline"
        );
        let first_prefill = first_full_receiver
            .try_recv()
            .expect("the timed-out recipient's prefill remains queued");
        assert!(matches!(first_prefill.as_ref(), ServerMessage::Pong));
    }

    #[tokio::test(start_paused = true)]
    async fn backpressured_bulk_delivery_releases_unrouted_healthy_recipient() {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(1),
            Arc::clone(&metrics),
        ));
        let healthy_player = PlayerId::from_u128(1);
        let blocked_player = PlayerId::from_u128(2);
        let (healthy, mut healthy_receiver) = legacy_delivery_handle(1);
        let (blocked, _blocked_receiver) = legacy_delivery_handle(1);
        blocked
            .sender
            .try_send(Arc::new(ServerMessage::Pong), None)
            .expect("blocked-recipient prefill must fit");
        {
            let mut clients = coordinator.local_clients.write().await;
            clients.insert(healthy_player, healthy);
            clients.insert(blocked_player, blocked);
        }
        let recipients = coordinator
            .local_clients
            .read()
            .await
            .iter()
            .map(|(player_id, handle)| (*player_id, handle.clone()))
            .collect();

        let task = {
            let coordinator = Arc::clone(&coordinator);
            tokio::spawn(async move {
                coordinator
                    .deliver_to_all(recipients, Arc::new(ServerMessage::Pong), None)
                    .await;
            })
        };

        for _ in 0..100 {
            if metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed)
                == 1
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed),
            1,
            "blocked recipient must enter its capacity wait"
        );
        assert!(
            !task.is_finished(),
            "bulk delivery must still be waiting on the blocked recipient"
        );

        let removed = coordinator
            .local_clients
            .write()
            .await
            .remove(&healthy_player)
            .expect("healthy recipient must still be routed");
        drop(removed);
        let delivered = healthy_receiver
            .try_recv()
            .expect("healthy recipient must receive the broadcast");
        assert!(matches!(delivered.as_ref(), ServerMessage::Pong));
        let terminal = healthy_receiver.try_recv();
        assert!(
            matches!(terminal, Err(mpsc::error::TryRecvError::Disconnected)),
            "unrouting the healthy recipient must terminate its queue while an unrelated peer is \
             still backpressured"
        );

        task.abort();
        let task_error = task
            .await
            .expect_err("aborted blocked delivery must not complete normally");
        assert!(task_error.is_cancelled());
    }

    #[tokio::test(start_paused = true)]
    async fn backpressured_delivery_deadline_starts_when_full_is_observed() {
        let metrics = Arc::new(ServerMetrics::new());
        let player_id = PlayerId::from_u128(1);
        let (handle, _receiver) = legacy_delivery_handle(1);
        handle
            .sender
            .try_send(Arc::new(ServerMessage::Pong), None)
            .expect("prefill must fit");
        let pending = match start_message_delivery_in_room(
            &metrics,
            Duration::from_secs(1),
            &player_id,
            &handle,
            DeliveryMessage::new(Arc::new(ServerMessage::Pong)),
            None,
        ) {
            DeliveryStart::Backpressured(pending) => pending,
            DeliveryStart::Complete(outcome) => {
                panic!("full queue unexpectedly completed with {outcome:?}")
            }
        };

        tokio::time::advance(Duration::from_millis(900)).await;
        let task_metrics = Arc::clone(&metrics);
        let task = tokio::spawn(async move {
            finish_backpressured_delivery_in_room(&task_metrics, pending).await
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(101)).await;

        assert_eq!(
            task.await.expect("deadline task must not panic").2,
            DeliveryOutcome::SlowConsumer,
            "only the unspent portion of the original grace may remain"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unrepresentable_backpressure_deadline_waits_for_capacity() {
        let metrics = Arc::new(ServerMetrics::new());
        let player_id = PlayerId::from_u128(1);
        let (handle, mut receiver) = legacy_delivery_handle(1);
        handle
            .sender
            .try_send(Arc::new(ServerMessage::Pong), None)
            .expect("prefill must fit");
        let pending = match start_message_delivery_in_room(
            &metrics,
            Duration::from_secs(u64::MAX),
            &player_id,
            &handle,
            DeliveryMessage::new(Arc::new(ServerMessage::RoomLeft)),
            None,
        ) {
            DeliveryStart::Backpressured(pending) => pending,
            DeliveryStart::Complete(outcome) => {
                panic!("full queue unexpectedly completed with {outcome:?}")
            }
        };

        let task_metrics = Arc::clone(&metrics);
        let task = tokio::spawn(async move {
            finish_backpressured_delivery_in_room(&task_metrics, pending).await
        });
        tokio::task::yield_now().await;
        assert!(
            !task.is_finished(),
            "deadline overflow must not expire a backpressured delivery immediately"
        );

        receiver.recv().await.expect("drain the queue prefill");
        let (_, _, outcome) = task.await.expect("delivery task must not panic");
        assert_eq!(outcome, DeliveryOutcome::Delivered);
        assert!(matches!(
            receiver.recv().await.as_deref(),
            Some(ServerMessage::RoomLeft)
        ));
        assert_eq!(
            metrics
                .websocket_slow_consumer_disconnects
                .load(Ordering::Relaxed),
            0
        );
    }

    #[tokio::test(start_paused = true)]
    async fn expired_backpressured_delivery_cannot_enqueue_after_capacity_returns() {
        let metrics = Arc::new(ServerMetrics::new());
        let player_id = PlayerId::from_u128(1);
        let (handle, mut receiver) = legacy_delivery_handle(1);
        handle
            .sender
            .try_send(Arc::new(ServerMessage::Pong), None)
            .expect("prefill must fit");
        let pending = match start_message_delivery_in_room(
            &metrics,
            Duration::from_secs(1),
            &player_id,
            &handle,
            DeliveryMessage::new(Arc::new(ServerMessage::Pong)),
            None,
        ) {
            DeliveryStart::Backpressured(pending) => pending,
            DeliveryStart::Complete(outcome) => {
                panic!("full queue unexpectedly completed with {outcome:?}")
            }
        };

        tokio::time::advance(Duration::from_millis(1_001)).await;
        let prefill = receiver
            .try_recv()
            .expect("capacity returns only after the deadline");
        assert!(matches!(prefill.as_ref(), ServerMessage::Pong));
        let (_, _, outcome) = finish_backpressured_delivery_in_room(&metrics, pending).await;

        assert_eq!(outcome, DeliveryOutcome::SlowConsumer);
        let late_delivery = receiver.try_recv();
        assert!(
            matches!(late_delivery, Err(mpsc::error::TryRecvError::Empty)),
            "an expired logical delivery must not use capacity returned after its deadline"
        );
        assert_eq!(
            metrics
                .websocket_deliveries_enqueued
                .load(Ordering::Relaxed),
            0
        );
        assert_eq!(
            metrics
                .websocket_slow_consumer_disconnects
                .load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            metrics.websocket_messages_dropped.load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            metrics
                .websocket_backpressure_events
                .load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
            1
        );
    }

    #[tokio::test]
    async fn production_limiters_export_exact_rejection_categories() {
        let config = super::ServerConfig {
            app_id_allowlist_enabled: true,
            rate_limit_config: crate::rate_limit::RateLimitConfig {
                max_room_creations: 0,
                max_join_attempts: 0,
                max_signals: 0,
                max_signal_errors: 0,
                max_inbound_error_replies: 0,
                time_window: Duration::from_secs(60),
                max_relay_bytes: 0,
                max_room_relay_bytes: 0,
            },
            ..super::ServerConfig::default()
        };
        let allowed_apps = vec![crate::config::AppRegistrationEntry {
            app_id: "limited".to_string(),
            app_name: "Limited".to_string(),
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: Some(1),
            max_relay_bytes: None,
            require_connect_token: None,
        }];
        let server = super::EnhancedGameServer::new(
            config,
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            crate::database::DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            allowed_apps,
        )
        .await
        .expect("construct production server");

        assert!(server
            .app_id_allowlist
            .resolve_app_id(
                "limited",
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            )
            .await
            .is_ok());
        assert!(server
            .app_id_allowlist
            .resolve_app_id(
                "limited",
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            )
            .await
            .is_err());

        let player_id = Uuid::new_v4();
        assert!(server
            .rate_limiter
            .check_room_creation(&player_id)
            .await
            .is_err());
        assert!(server
            .rate_limiter
            .check_join_attempt(&player_id)
            .await
            .is_err());
        assert!(server.rate_limiter.check_signal(&player_id).await.is_err());
        assert!(server
            .rate_limiter
            .check_signal_error(&player_id)
            .await
            .is_err());

        let snapshot = server.metrics.snapshot().await;
        let rate_limits = &snapshot.rate_limiting;
        assert_eq!(rate_limits.rate_limit_rejections, 5);
        assert_eq!(rate_limits.auth_rejections, 1);
        assert_eq!(rate_limits.room_creation_rejections, 1);
        assert_eq!(rate_limits.join_attempt_rejections, 1);
        assert_eq!(rate_limits.signal_rejections, 1);
        assert_eq!(rate_limits.signal_error_rejections, 1);
        assert_eq!(
            rate_limits.rate_limit_rejections,
            rate_limits.auth_rejections
                + rate_limits.room_creation_rejections
                + rate_limits.join_attempt_rejections
                + rate_limits.signal_rejections
                + rate_limits.signal_error_rejections
        );

        let rendered = crate::websocket::prometheus::render_prometheus_metrics(
            &snapshot,
            &crate::server::OutboundQueueSample::default(),
            &crate::server::LiveStateSample::default(),
            &crate::websocket::SocketIoSample::default(),
            tokio::time::Instant::now(),
        );
        for expected in [
            "signal_fish_rate_limit_rejections_total 5",
            "signal_fish_rate_limit_auth_rejections_total 1",
            "signal_fish_rate_limit_room_creation_rejections_total 1",
            "signal_fish_rate_limit_join_attempt_rejections_total 1",
            "signal_fish_rate_limit_signal_rejections_total 1",
            "signal_fish_rate_limit_signal_error_rejections_total 1",
        ] {
            assert!(rendered.contains(expected), "missing {expected}");
        }
        for removed in [
            "signal_fish_rate_limit_resets_total",
            "signal_fish_rate_limit_minute_",
            "signal_fish_rate_limit_hour_",
            "signal_fish_rate_limit_day_",
        ] {
            assert!(!rendered.contains(removed), "stale series {removed}");
        }
    }

    /// Issue #552: an allowlist reload must prune the `app_relay_bytes`
    /// series of revoked app IDs — a departed tenant must not keep surfacing
    /// in the snapshot and Prometheus output for the life of the process —
    /// while surviving series keep their counts, and a re-added app ID starts
    /// fresh only when new traffic arrives.
    #[tokio::test]
    async fn allowlist_reload_prunes_revoked_app_relay_series() {
        fn app_entry(app_id: &str) -> crate::config::AppRegistrationEntry {
            crate::config::AppRegistrationEntry {
                app_id: app_id.to_string(),
                app_name: app_id.to_string(),
                max_rooms: None,
                max_players_per_room: None,
                rate_limit_per_minute: None,
                max_relay_bytes: None,
                require_connect_token: None,
            }
        }

        let config = super::ServerConfig {
            app_id_allowlist_enabled: true,
            ..super::ServerConfig::default()
        };
        let server = super::EnhancedGameServer::new(
            config,
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            crate::database::DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            vec![app_entry("kept-app"), app_entry("revoked-app")],
        )
        .await
        .expect("construct server with allowlist");

        let kept_id = crate::auth::middleware::deterministic_uuid("kept-app");
        let revoked_id = crate::auth::middleware::deterministic_uuid("revoked-app");
        server.metrics.record_app_relay_bytes(&kept_id, 500);
        server.metrics.record_app_relay_bytes(&revoked_id, 900);
        assert!(server
            .metrics
            .app_relay_bytes_snapshot()
            .contains_key(&revoked_id));

        let reload = server
            .reload_allowed_apps(vec![app_entry("kept-app")])
            .expect("reload applies");
        assert!(reload.applied);
        assert_eq!(reload.removed, vec!["revoked-app".to_string()]);

        let snapshot = server.metrics.app_relay_bytes_snapshot();
        assert!(
            !snapshot.contains_key(&revoked_id),
            "the revoked app's series must be pruned on reload"
        );
        assert_eq!(
            snapshot.get(&kept_id),
            Some(&500),
            "a surviving app's series must keep its counts"
        );

        // Prometheus output agrees with the snapshot.
        let rendered = crate::websocket::prometheus::render_prometheus_metrics(
            &server.metrics.snapshot().await,
            &crate::server::OutboundQueueSample::default(),
            &crate::server::LiveStateSample::default(),
            &crate::websocket::SocketIoSample::default(),
            tokio::time::Instant::now(),
        );
        assert!(
            !rendered.contains(&format!("app_id=\"{revoked_id}\"")),
            "the revoked app's Prometheus series must be gone"
        );
        assert!(
            rendered.contains(&format!("app_id=\"{kept_id}\"}} 500")),
            "the surviving app's Prometheus series must remain"
        );

        // Re-adding the same app ID must not resurrect old counts: the series
        // only exists once new traffic is recorded.
        server
            .reload_allowed_apps(vec![app_entry("kept-app"), app_entry("revoked-app")])
            .expect("reload applies");
        assert!(
            !server
                .metrics
                .app_relay_bytes_snapshot()
                .contains_key(&revoked_id),
            "re-adding a revoked app must start from no series"
        );
        server.metrics.record_app_relay_bytes(&revoked_id, 1);
        assert_eq!(
            server.metrics.app_relay_bytes_snapshot().get(&revoked_id),
            Some(&1),
            "new traffic after re-adding starts a fresh series"
        );
    }

    #[tokio::test]
    async fn library_constructor_rejects_unjoinable_generated_room_codes() {
        let config = super::ServerConfig {
            room_code_prefix: Some("EU-".to_string()),
            ..super::ServerConfig::default()
        };
        let result = super::EnhancedGameServer::new(
            config,
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            crate::database::DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await;

        let error = match result {
            Ok(_) => panic!("invalid prefix must fail before server construction"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("server.room_code_prefix must contain only ASCII alphanumeric"),
            "constructor must report the exact invalid generation field: {error}"
        );
    }

    #[tokio::test]
    async fn library_constructor_rejects_nonportable_outbound_limits() {
        for (invalid, expected) in [
            (0, "max_outbound_message_size must be greater than 0"),
            (
                crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE + 1,
                "max_outbound_message_size (67108865) must not exceed",
            ),
        ] {
            let config = super::ServerConfig {
                max_outbound_message_size: invalid,
                ..super::ServerConfig::default()
            };
            let result = super::EnhancedGameServer::new(
                config,
                crate::config::ProtocolConfig::default(),
                crate::config::RelayTypeConfig::default(),
                crate::config::SessionConfig::default(),
                crate::config::TurnConfig::default(),
                crate::database::DatabaseConfig::InMemory,
                crate::config::MetricsConfig::default(),
                crate::config::CoordinationConfig::default(),
                crate::config::TransportSecurityConfig::default(),
                Vec::new(),
            )
            .await;

            let error = match result {
                Ok(_) => panic!("outbound limit {invalid} must fail before server construction"),
                Err(error) => error,
            };
            assert!(
                error.to_string().contains(expected),
                "constructor must report the invalid outbound limit: {error}"
            );
        }
    }

    #[tokio::test]
    async fn library_constructor_rejects_inverted_message_caps() {
        let config = super::ServerConfig {
            max_message_size: 2_097_152,
            max_outbound_message_size: 1_048_576,
            ..super::ServerConfig::default()
        };
        let result = super::EnhancedGameServer::new(
            config,
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            crate::database::DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await;

        let error = match result {
            Ok(_) => panic!("inverted message caps must fail before server construction"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("max_message_size (2097152)")
                && error
                    .to_string()
                    .contains("max_outbound_message_size (1048576)"),
            "constructor must name the contradictory pairing: {error}"
        );
        assert!(
            error.to_string().contains("relay projection headroom"),
            "constructor must state the envelope-headroom requirement: {error}"
        );
    }

    /// Equality is part of the same failure class as inversion: the relayed
    /// frame grows by the relay envelope, so a matching outbound cap admits
    /// frames it cannot re-emit.
    #[tokio::test]
    async fn library_constructor_rejects_message_caps_without_relay_headroom() {
        let inbound = 1_048_576;
        let config = super::ServerConfig {
            max_message_size: inbound,
            max_outbound_message_size: inbound,
            ..super::ServerConfig::default()
        };
        let result = super::EnhancedGameServer::new(
            config,
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            crate::database::DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await;

        let error = match result {
            Ok(_) => panic!("caps without relay headroom must fail before server construction"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("relay projection headroom"),
            "constructor must state the envelope-headroom requirement: {error}"
        );
    }

    #[tokio::test]
    async fn library_constructor_rejects_signal_cap_above_message_cap() {
        let config = super::ServerConfig {
            max_signal_bytes: 65_537,
            ..super::ServerConfig::default()
        };
        let result = super::EnhancedGameServer::new(
            config,
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            crate::database::DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await;

        let error = match result {
            Ok(_) => panic!("dead signal caps must fail before server construction"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("max_signal_bytes (65537) must not exceed security.max_message_size"),
            "constructor must name the dead signal cap: {error}"
        );
    }
}

#[cfg(test)]
mod connect_token_tests {
    use super::EnhancedGameServer;
    use base64::Engine as _;
    use ed25519_dalek::{Signer, SigningKey};
    use sha2::{Digest, Sha256};

    /// Deterministic 32-byte test seed from a label.
    fn seed(label: &[u8]) -> [u8; 32] {
        Sha256::digest(label).into()
    }

    fn key_config(signing: &SigningKey) -> crate::config::ConnectTokenConfig {
        crate::config::ConnectTokenConfig {
            public_key: base64::engine::general_purpose::STANDARD.encode(signing.verifying_key()),
            public_key_path: None,
            required: false,
        }
    }

    fn security_with_key(signing: &SigningKey) -> crate::config::SecurityConfig {
        crate::config::SecurityConfig {
            connect_token: Some(key_config(signing)),
            ..crate::config::SecurityConfig::default()
        }
    }

    fn mint(signing: &SigningKey, app_id: &str, exp: i64, nonce: &str) -> String {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let payload = serde_json::json!({ "app_id": app_id, "exp": exp, "nonce": nonce });
        let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        let signed = format!("sfct_v1.{payload_b64}");
        let signature = signing.sign(signed.as_bytes());
        format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes()))
    }

    /// Current Unix seconds, matching the wall clock the server verifies
    /// against.
    fn unix_now() -> i64 {
        i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_secs(),
        )
        .expect("unix seconds fit i64")
    }

    async fn test_server() -> anyhow::Result<std::sync::Arc<EnhancedGameServer>> {
        EnhancedGameServer::new(
            super::ServerConfig::default(),
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            crate::database::DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await
    }

    /// Issue #517: install/verify round trip, fail-closed refusal before any
    /// key is installed, and reload rotation + removal semantics.
    #[tokio::test]
    async fn connect_token_key_installs_verifies_rotates_and_removes() {
        let server = test_server().await.expect("server constructs");

        // Fail closed: a presented token without any configured key.
        assert!(matches!(
            server.verify_connect_token("app", "sfct_v1.A.B"),
            Err(crate::security::connect_token::ConnectTokenError::NoKeyConfigured)
        ));

        let signing = SigningKey::from_bytes(&seed(b"server-key"));
        assert!(server
            .install_connect_token_key(&security_with_key(&signing))
            .expect("valid key installs"));

        let now = unix_now();
        let token = mint(&signing, "mb_app_one", now + 120, "nonce-1");
        server
            .verify_connect_token("mb_app_one", &token)
            .expect("a freshly minted token for the right app verifies");
        // Expiry and binding failures surface as the one wire-relevant
        // rejection class.
        assert!(server.verify_connect_token("other-app", &token).is_err());
        assert!(server
            .verify_connect_token("mb_app_one", &mint(&signing, "mb_app_one", now - 1, "n"))
            .is_err());

        // Rotation: a new key verifies new tokens and refuses old ones.
        let rotated = SigningKey::from_bytes(&seed(b"rotated-key"));
        assert!(server
            .install_connect_token_key(&security_with_key(&rotated))
            .expect("rotated key installs"));
        assert!(server.verify_connect_token("mb_app_one", &token).is_err());
        let fresh = mint(&rotated, "mb_app_one", now + 120, "nonce-2");
        server
            .verify_connect_token("mb_app_one", &fresh)
            .expect("token minted by the rotated key verifies");

        // Removal refuses presented tokens again.
        let removed = crate::config::SecurityConfig {
            connect_token: None,
            ..crate::config::SecurityConfig::default()
        };
        assert!(!server
            .install_connect_token_key(&removed)
            .expect("removal applies"));
        assert!(matches!(
            server.verify_connect_token("mb_app_one", &fresh),
            Err(crate::security::connect_token::ConnectTokenError::NoKeyConfigured)
        ));
    }

    /// A corrupt configured key is rejected by the installer without
    /// touching the running key (the SIGHUP fail-closed contract).
    #[tokio::test]
    async fn corrupt_key_is_refused_and_keeps_the_running_key() {
        let server = test_server().await.expect("server constructs");
        let signing = SigningKey::from_bytes(&seed(b"running-key"));
        server
            .install_connect_token_key(&security_with_key(&signing))
            .expect("valid key installs");

        let corrupt = crate::config::SecurityConfig {
            connect_token: Some(crate::config::ConnectTokenConfig {
                public_key: "not-a-valid-key".to_string(),
                public_key_path: None,
                required: false,
            }),
            ..crate::config::SecurityConfig::default()
        };
        let error = server
            .install_connect_token_key(&corrupt)
            .expect_err("corrupt key must be refused");
        assert!(
            error.to_string().contains("security.connect_token"),
            "the error must name the config seam: {error}"
        );

        // The running key still verifies.
        let now = unix_now();
        let token = mint(&signing, "app", now + 60, "n");
        server
            .verify_connect_token("app", &token)
            .expect("the running key survives the failed install");
    }

    /// The server-global enforcement posture (issue #574) installs with the
    /// key and survives a failed install untouched, exactly like the key
    /// itself.
    #[tokio::test]
    async fn enforcement_posture_installs_and_survives_failed_installs() {
        let server = test_server().await.expect("server constructs");
        assert!(
            !server.connect_token_required(),
            "no posture is armed on a fresh server"
        );

        let signing = SigningKey::from_bytes(&seed(b"posture-key"));
        let mut security = crate::config::SecurityConfig {
            connect_token: Some(key_config(&signing)),
            ..crate::config::SecurityConfig::default()
        };
        security.connect_token.as_mut().expect("key set").required = true;
        server
            .install_connect_token_key(&security)
            .expect("valid key installs");
        assert!(server.connect_token_required());

        // A corrupt install (required arm, but a broken key) is rejected
        // before either store is touched: the running posture stays armed.
        let mut corrupt = crate::config::SecurityConfig {
            connect_token: Some(key_config(&signing)),
            ..crate::config::SecurityConfig::default()
        };
        corrupt.connect_token.as_mut().expect("key set").public_key = "not-a-valid-key".to_string();
        corrupt.connect_token.as_mut().expect("key set").required = true;
        assert!(server.install_connect_token_key(&corrupt).is_err());
        assert!(server.connect_token_required());

        // Re-arming with the flag off (key still configured) disarms it.
        server
            .install_connect_token_key(&security_with_key(&signing))
            .expect("optional posture installs");
        assert!(!server.connect_token_required());

        // Removing the block disarms a formerly-required deployment too.
        let removed = crate::config::SecurityConfig {
            connect_token: None,
            ..crate::config::SecurityConfig::default()
        };
        server
            .install_connect_token_key(&removed)
            .expect("removal applies");
        assert!(!server.connect_token_required());
    }
}
