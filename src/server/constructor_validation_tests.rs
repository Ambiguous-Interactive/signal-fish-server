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
                inputs.server.event_buffer_size = crate::config::server::MAX_EVENT_BUFFER_SIZE + 1;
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
            expected: "max_connection_info_bytes (65537) must not exceed security.max_message_size",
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
