//! Configuration validation functions.

use super::security::{ClientAuthMode, GameDataBytesLimits, TlsCryptoProvider};
use super::{Config, RelayTypeConfig};
use std::path::Path;
use std::time::Duration;

/// Constructor-owned settings projected into one validation view.
///
/// The file-loaded configuration stores seconds as integers while the public
/// library API uses [`Duration`]. Keeping both projections behind this view
/// makes the binary and library construction paths share the exact runtime
/// invariants without coupling the constructor to listener-only CORS/TLS-file
/// validation.
struct RuntimeServerValidation<'a> {
    default_max_players: u8,
    ping_timeout: Duration,
    room_cleanup_interval: Duration,
    max_rooms_per_game: usize,
    max_rooms: usize,
    rate_limit_time_window: Duration,
    max_room_creations: u32,
    max_join_attempts: u32,
    max_signals: u32,
    max_inbound_error_replies: u32,
    inactive_room_timeout: Duration,
    max_message_size: usize,
    max_outbound_message_size: usize,
    max_signal_bytes: usize,
    max_connection_info_bytes: usize,
    max_game_data_bytes: Option<GameDataBytesLimits>,
    max_connections_per_ip: usize,
    max_connections: usize,
    enable_reconnection: bool,
    reconnection_window: Duration,
    event_buffer_size: usize,
    heartbeat_throttle: Duration,
    max_relay_bytes: u64,
    max_room_relay_bytes: u64,
    websocket: &'a super::WebSocketConfig,
}

impl<'a> RuntimeServerValidation<'a> {
    fn from_loaded(config: &'a Config) -> Self {
        Self {
            default_max_players: config.server.default_max_players,
            ping_timeout: Duration::from_secs(config.server.ping_timeout),
            room_cleanup_interval: Duration::from_secs(config.server.room_cleanup_interval),
            max_rooms_per_game: config.server.max_rooms_per_game,
            max_rooms: config.server.max_rooms,
            rate_limit_time_window: Duration::from_secs(config.rate_limit.time_window),
            max_room_creations: config.rate_limit.max_room_creations,
            max_join_attempts: config.rate_limit.max_join_attempts,
            max_signals: config.rate_limit.max_signals,
            max_inbound_error_replies: config.rate_limit.max_inbound_error_replies,
            inactive_room_timeout: Duration::from_secs(config.server.inactive_room_timeout),
            max_message_size: config.security.max_message_size,
            max_outbound_message_size: config.security.max_outbound_message_size,
            max_signal_bytes: config.security.max_signal_bytes,
            max_connection_info_bytes: config.security.max_connection_info_bytes,
            max_game_data_bytes: config.security.max_game_data_bytes.clone(),
            max_connections_per_ip: config.security.max_connections_per_ip,
            max_connections: config.security.max_connections,
            enable_reconnection: config.server.enable_reconnection,
            reconnection_window: Duration::from_secs(config.server.reconnection_window),
            event_buffer_size: config.server.event_buffer_size,
            heartbeat_throttle: Duration::from_secs(config.server.heartbeat_throttle_secs),
            max_relay_bytes: config.rate_limit.max_relay_bytes,
            max_room_relay_bytes: config.rate_limit.max_room_relay_bytes,
            websocket: &config.websocket,
        }
    }

    fn from_runtime(config: &'a crate::server::ServerConfig) -> Self {
        Self {
            default_max_players: config.default_max_players,
            ping_timeout: config.ping_timeout,
            room_cleanup_interval: config.room_cleanup_interval,
            max_rooms_per_game: config.max_rooms_per_game,
            max_rooms: config.max_rooms,
            rate_limit_time_window: config.rate_limit_config.time_window,
            max_room_creations: config.rate_limit_config.max_room_creations,
            max_join_attempts: config.rate_limit_config.max_join_attempts,
            max_signals: config.rate_limit_config.max_signals,
            max_inbound_error_replies: config.rate_limit_config.max_inbound_error_replies,
            inactive_room_timeout: config.inactive_room_timeout,
            max_message_size: config.max_message_size,
            max_outbound_message_size: config.max_outbound_message_size,
            max_signal_bytes: config.max_signal_bytes,
            max_connection_info_bytes: config.max_connection_info_bytes,
            max_game_data_bytes: config.max_game_data_bytes.clone(),
            max_connections_per_ip: config.max_connections_per_ip,
            max_connections: config.max_connections,
            enable_reconnection: config.enable_reconnection,
            reconnection_window: config.reconnection_window,
            event_buffer_size: config.event_buffer_size,
            heartbeat_throttle: config.heartbeat_throttle,
            max_relay_bytes: config.rate_limit_config.max_relay_bytes,
            max_room_relay_bytes: config.rate_limit_config.max_room_relay_bytes,
            websocket: &config.websocket_config,
        }
    }

    fn validate(
        &self,
        protocol: &super::ProtocolConfig,
        reject_zero_rate_budgets: bool,
    ) -> anyhow::Result<()> {
        if self.event_buffer_size > super::server::MAX_EVENT_BUFFER_SIZE {
            anyhow::bail!(
                "server.event_buffer_size must not exceed {} (configured: {})",
                super::server::MAX_EVENT_BUFFER_SIZE,
                self.event_buffer_size
            );
        }

        if self.max_message_size == 0 {
            anyhow::bail!(
                "security.max_message_size must be greater than 0: a zero cap rejects every \
                 WebSocket message before it can be processed"
            );
        }
        if self.max_outbound_message_size == 0 {
            anyhow::bail!(
                "security.max_outbound_message_size must be greater than 0: a zero cap rejects every server message"
            );
        }
        if self.max_outbound_message_size > crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE {
            anyhow::bail!(
                "security.max_outbound_message_size ({}) must not exceed the portable protocol maximum ({})",
                self.max_outbound_message_size,
                crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE,
            );
        }
        if self.max_outbound_message_size
            < self
                .max_message_size
                .saturating_add(crate::config::defaults::RELAY_ENVELOPE_HEADROOM_BYTES)
        {
            anyhow::bail!(
                "security.max_message_size ({}) leaves security.max_outbound_message_size ({}) \
                 without the required {}-byte relay projection headroom: the server re-emits \
                 an admitted frame with the relay envelope (sender id, delivery stamps), \
                 which grows it past the outbound cap and would close every recipient with \
                 `1009 outbound_message_too_large`",
                self.max_message_size,
                self.max_outbound_message_size,
                crate::config::defaults::RELAY_ENVELOPE_HEADROOM_BYTES,
            );
        }
        if self.max_signal_bytes == 0 {
            anyhow::bail!("security.max_signal_bytes must be greater than 0");
        }
        if self.max_signal_bytes > self.max_message_size {
            anyhow::bail!(
                "security.max_signal_bytes ({}) must not exceed security.max_message_size ({}): \
                 a Signal frame that large would be rejected by the message size cap first, \
                 so the configured signal cap could never take effect",
                self.max_signal_bytes,
                self.max_message_size
            );
        }
        if self.max_connection_info_bytes == 0 {
            anyhow::bail!(
                "security.max_connection_info_bytes must be greater than 0: a zero cap rejects \
                 every ProvideConnectionInfo, so peers could never exchange legacy handoff \
                 metadata"
            );
        }
        if let Some(limits) = &self.max_game_data_bytes {
            if limits.is_empty() {
                anyhow::bail!(
                    "security.max_game_data_bytes configures no encoding cap: drop the block \
                     (every encoding keeps the max_message_size cap) or name at least one \
                     encoding to cap"
                );
            }
            for (encoding, cap) in limits.configured_in_canonical_order() {
                if cap == 0 {
                    anyhow::bail!(
                        "security.max_game_data_bytes.{} must be greater than 0: a zero cap \
                         rejects every game-data payload for that encoding (issue #634)",
                        encoding.as_wire_str()
                    );
                }
                if cap > self.max_message_size {
                    anyhow::bail!(
                        "security.max_game_data_bytes.{} ({}) must not exceed \
                         security.max_message_size ({}): a payload that large would be \
                         rejected by the message size cap first, so the configured cap could \
                         never take effect",
                        encoding.as_wire_str(),
                        cap,
                        self.max_message_size
                    );
                }
            }
        }
        if self.max_connection_info_bytes > self.max_message_size {
            anyhow::bail!(
                "security.max_connection_info_bytes ({}) must not exceed \
                 security.max_message_size ({}): a metadata frame that large would be rejected \
                 by the message size cap first, so the configured cap could never take effect",
                self.max_connection_info_bytes,
                self.max_message_size
            );
        }
        // Necessary bound, not sufficient: it covers the self-declared entry
        // payloads alone and not the per-member envelope fields (ids, names,
        // relay labels, timestamps), so an operator at the exact boundary
        // should keep additional headroom. The write-time outbound check
        // remains the backstop for anything that slips past (#524).
        if self
            .max_connection_info_bytes
            .saturating_mul(usize::from(protocol.max_players_limit))
            > self.max_outbound_message_size
        {
            anyhow::bail!(
                "security.max_connection_info_bytes ({}) combined with \
                 protocol.max_players_limit ({}) can produce a roster payload of {} bytes \
                 (the entry payloads alone), exceeding security.max_outbound_message_size \
                 ({}): every member's metadata entry is broadcast to every other member in \
                 `GameStarting.peer_connections` and room snapshots (the latter for v2 \
                 recipients), and an aggregate payload \
                 past the outbound cap would close every recipient with \
                 `1009 outbound_message_too_large` (issue #524)",
                self.max_connection_info_bytes,
                protocol.max_players_limit,
                self.max_connection_info_bytes
                    .saturating_mul(usize::from(protocol.max_players_limit)),
                self.max_outbound_message_size
            );
        }

        if self.room_cleanup_interval.is_zero() {
            anyhow::bail!(
                "server.room_cleanup_interval must be greater than 0 seconds \
                 (it is the period of the room/client/token cleanup task)"
            );
        }
        if self.rate_limit_time_window.is_zero() {
            anyhow::bail!(
                "rate_limit.time_window must be greater than 0 seconds \
                 (it is the rate-limit window width and the limiter cleanup interval)"
            );
        }
        // ReconnectionManager stores whole seconds. A positive sub-second
        // Duration is therefore just as dead as zero at this boundary.
        if self.reconnection_window < Duration::from_secs(1) {
            anyhow::bail!(
                "server.reconnection_window must be at least 1 second: a shorter window \
                 expires every reconnection token instantly, silently disabling reconnection \
                 while server.enable_reconnection is true; disable reconnection explicitly \
                 with server.enable_reconnection=false instead"
            );
        }

        if self.max_connections_per_ip == 0 {
            anyhow::bail!(
                "security.max_connections_per_ip must be greater than 0: a zero cap rejects every \
                 WebSocket registration with IpLimitExceeded"
            );
        }
        if self.max_connections == 0 {
            anyhow::bail!(
                "security.max_connections must be greater than 0: a zero cap rejects every \
                 WebSocket registration with CapacityExceeded"
            );
        }
        if self.max_connections_per_ip > self.max_connections {
            anyhow::bail!(
                "security.max_connections_per_ip ({}) must not exceed security.max_connections ({}): \
                 the server-wide ceiling bounds every registration, so a per-IP cap above it could \
                 never take effect",
                self.max_connections_per_ip,
                self.max_connections
            );
        }
        if self.max_rooms_per_game == 0 {
            anyhow::bail!(
                "server.max_rooms_per_game must be greater than 0: a zero cap rejects every \
                 room creation"
            );
        }
        if self.max_rooms == 0 {
            anyhow::bail!(
                "server.max_rooms must be greater than 0: a zero server-wide cap rejects every \
                 room creation"
            );
        }
        // Direct library users deliberately use zero operation budgets to test
        // and observe exact rejection behavior. The production Config path has
        // no total-lockdown use case and retains its stricter admission rule.
        if reject_zero_rate_budgets {
            if self.max_room_creations == 0 {
                anyhow::bail!(
                    "rate_limit.max_room_creations must be greater than 0: a zero budget rejects every \
                     room creation before the per-game room cap is even consulted"
                );
            }
            if self.max_join_attempts == 0 {
                anyhow::bail!(
                    "rate_limit.max_join_attempts must be greater than 0: a zero budget rejects every \
                     room-creation, seated-join, and spectator-join attempt"
                );
            }
            if self.max_signals == 0 {
                anyhow::bail!(
                    "rate_limit.max_signals must be greater than 0: a zero budget rejects every \
                     WebRTC Signal message, so peers can never exchange connection candidates"
                );
            }
            if self.max_inbound_error_replies == 0 {
                anyhow::bail!(
                    "rate_limit.max_inbound_error_replies must be greater than 0: a zero \
                     budget closes every connection on its first rejected frame"
                );
            }
            if self.max_relay_bytes == 0 {
                anyhow::bail!(
                    "rate_limit.max_relay_bytes must be greater than 0: a zero budget rejects \
                     every relayed game-data frame, so peers can never exchange gameplay traffic"
                );
            }
            if self.max_room_relay_bytes == 0 {
                anyhow::bail!(
                    "rate_limit.max_room_relay_bytes must be greater than 0: a zero budget \
                     rejects every relayed game-data frame in every room"
                );
            }
        }

        if protocol.max_game_name_length == 0 {
            anyhow::bail!(
                "protocol.max_game_name_length must be greater than 0: a zero cap rejects every \
                 game name, so no room can ever be created"
            );
        }
        if protocol.max_player_name_length == 0 {
            anyhow::bail!(
                "protocol.max_player_name_length must be greater than 0: a zero cap rejects every \
                 player name, so no client can ever join a room"
            );
        }
        if protocol.max_players_limit == 0 {
            anyhow::bail!(
                "protocol.max_players_limit must be greater than 0: a zero ceiling rejects every \
                 requested room capacity, so no client can ever join a room"
            );
        }
        if protocol.enable_game_data_codecs && !protocol.enable_compact_game_data {
            anyhow::bail!(
                "protocol.enable_game_data_codecs needs protocol.enable_compact_game_data: \
                 codec frames are compact frames (#2057)"
            );
        }
        if self.default_max_players == 0 {
            anyhow::bail!(
                "server.default_max_players must be greater than 0: a zero default rejects every \
                 room created without an explicit capacity with InvalidMaxPlayers"
            );
        }
        if self.default_max_players > protocol.max_players_limit {
            anyhow::bail!(
                "server.default_max_players ({}) must not exceed protocol.max_players_limit ({}): \
                 rooms created without an explicit capacity use default_max_players, and every \
                 such room would be rejected at request time with InvalidMaxPlayers",
                self.default_max_players,
                protocol.max_players_limit
            );
        }

        if self.inactive_room_timeout.is_zero() {
            anyhow::bail!(
                "server.inactive_room_timeout must be greater than 0 seconds: a zero deadline \
                 lets room GC delete occupied rooms as soon as their activity refreshes go \
                 quiet between heartbeats and game data"
            );
        }
        if !self.heartbeat_throttle.is_zero()
            && self.heartbeat_throttle >= self.inactive_room_timeout
        {
            anyhow::bail!(
                "server.heartbeat_throttle_secs ({}) must be less than \
                 server.inactive_room_timeout ({}): the room-activity refresh is throttled on \
                 heartbeat_throttle_secs, so a throttle at or above the inactive-room deadline \
                 lets GC reap an occupied room whose members are still active",
                self.heartbeat_throttle.as_secs_f64(),
                self.inactive_room_timeout.as_secs_f64()
            );
        }

        self.websocket.validate()?;
        let slow_consumer_timeout = Duration::from_millis(self.websocket.slow_consumer_timeout_ms);
        if !self.ping_timeout.is_zero() && slow_consumer_timeout >= self.ping_timeout {
            anyhow::bail!(
                "websocket.slow_consumer_timeout_ms ({}) must be less than \
                 server.ping_timeout ({:?} = {} ms): a slow-consumer park that can outlast the \
                 ping deadline lets the activity reaper evict the HEALTHY sender (close 4003) \
                 before its slow recipient is disconnected (timeout inversion)",
                self.websocket.slow_consumer_timeout_ms,
                self.ping_timeout,
                self.ping_timeout.as_millis(),
            );
        }

        Ok(())
    }
}

/// Reject relay labels that are blank, control-bearing, or oversized before
/// they are echoed verbatim into room/peer protocol metadata.
fn validate_relay_labels(relay: &RelayTypeConfig) -> anyhow::Result<()> {
    let validate_label = |field: &str, label: &str| -> anyhow::Result<()> {
        if label.trim().is_empty() {
            anyhow::bail!("relay.{field} must not be blank");
        }
        if !crate::auth::app_id_is_log_safe(label) {
            anyhow::bail!(
                "relay.{field} contains control characters or exceeds the {}-byte limit: it is \
                 echoed verbatim into room-state metadata and could push every room-state payload \
                 past max_outbound_message_size, disconnecting recipients",
                crate::auth::MAX_APP_ID_LENGTH
            );
        }
        Ok(())
    };

    validate_label("default_relay_type", &relay.default_relay_type)?;
    for (game, label) in &relay.game_relay_mappings {
        // Match app-ID admission: the key must be non-blank, and the
        // log-safety check runs before any echo so the label error below
        // cannot carry an injection payload.
        if game.trim().is_empty() {
            anyhow::bail!("relay.game_relay_mappings contains a blank game key");
        }
        if !crate::auth::app_id_is_log_safe(game) {
            anyhow::bail!(
                "relay.game_relay_mappings contains a game key with control characters or \
                 exceeding the {}-byte limit",
                crate::auth::MAX_APP_ID_LENGTH
            );
        }
        validate_label(&format!("game_relay_mappings[{game}]"), label)?;
    }
    Ok(())
}

fn validate_app_registrations(apps: &[super::AppRegistrationEntry]) -> anyhow::Result<()> {
    let mut app_ids = std::collections::HashSet::new();
    for (index, app) in apps.iter().enumerate() {
        if app.app_id.trim().is_empty() {
            anyhow::bail!("security.allowed_apps[{index}].app_id must not be blank");
        }
        if !crate::auth::app_id_is_log_safe(&app.app_id) {
            anyhow::bail!(
                "security.allowed_apps[{index}].app_id contains control characters or exceeds \
                 the {}-byte limit",
                crate::auth::MAX_APP_ID_LENGTH
            );
        }
        if !app_ids.insert(app.app_id.as_str()) {
            anyhow::bail!(
                "security.allowed_apps[{index}].app_id duplicates an earlier entry: {:?}",
                app.app_id
            );
        }
        if app.app_name.trim().is_empty() {
            anyhow::bail!("security.allowed_apps[{index}].app_name must not be blank");
        }
        if app.max_rooms == Some(0) {
            anyhow::bail!(
                "security.allowed_apps[{index}].max_rooms must be greater than 0 when set: a \
                 zero cap rejects every room creation for this app"
            );
        }
        if app.max_players_per_room == Some(0) {
            anyhow::bail!(
                "security.allowed_apps[{index}].max_players_per_room must be greater than 0 when \
                 set: a zero cap rejects every join for this app"
            );
        }
        if app.rate_limit_per_minute == Some(0) {
            anyhow::bail!(
                "security.allowed_apps[{index}].rate_limit_per_minute must be greater than 0 \
                 when set: a zero budget rejects every Authenticate for this app"
            );
        }
        if app.max_relay_bytes == Some(0) {
            anyhow::bail!(
                "security.allowed_apps[{index}].max_relay_bytes must be greater than 0 when \
                 set: a zero relay budget rejects every relayed game-data frame for this \
                 app, so its players can never exchange gameplay traffic"
            );
        }
    }
    Ok(())
}

fn validate_token_binding(
    transport: &super::TransportSecurityConfig,
    built_in_tls_active: bool,
) -> anyhow::Result<()> {
    let binding = &transport.token_binding;
    if binding.required && !binding.enabled {
        anyhow::bail!(
            "security.transport.token_binding.required=true requires \
             security.transport.token_binding.enabled=true"
        );
    }
    if binding.enabled {
        if binding.scheme
            == crate::security::token_binding::TokenBindingScheme::SecWebsocketKeySha256
        {
            anyhow::bail!(
                "security.transport.token_binding.scheme=sec_websocket_key_sha256 is protocol-v1 \
                 compatibility syntax and cannot be enabled because it lacks server freshness; use \
                 server_nonce_hkdf_sha256"
            );
        }
        if binding.required && !built_in_tls_active {
            anyhow::bail!(
                "security.transport.token_binding.required=true requires active built-in TLS \
                 (set security.transport.tls.enabled=true and compile with `--features tls`)"
            );
        }
        if binding.subprotocol.trim().is_empty() {
            anyhow::bail!("security.transport.token_binding.subprotocol must not be empty");
        }
        if binding.subprotocol != binding.subprotocol.trim() {
            anyhow::bail!(
                "security.transport.token_binding.subprotocol must not carry leading or \
                 trailing whitespace: no client offer can match the configured value"
            );
        }
        if !crate::security::token_binding::token_binding_subprotocol_is_valid_token(
            &binding.subprotocol,
        ) {
            anyhow::bail!(
                "security.transport.token_binding.subprotocol must be a valid HTTP token: \
                 use ASCII letters, digits, or !#$%&'*+-.^_`|~; separators, whitespace, \
                 controls, and non-ASCII characters cannot be negotiated"
            );
        }
        if !crate::security::token_binding::token_binding_subprotocol_is_v2_compatible(
            &binding.subprotocol,
        ) {
            anyhow::bail!(
                "security.transport.token_binding.subprotocol={} uses Signal Fish's reserved \
                 protocol namespace but does not name the v2 wire contract; use {} or a custom \
                 non-reserved alias",
                binding.subprotocol,
                crate::security::token_binding::TOKEN_BINDING_SUBPROTOCOL_V2
            );
        }
        if binding.require_client_fingerprint {
            if !binding.required {
                anyhow::bail!(
                    "security.transport.token_binding.require_client_fingerprint=true requires \
                     security.transport.token_binding.required=true so clients cannot bypass \
                     certificate binding by omitting the subprotocol"
                );
            }
            if !built_in_tls_active {
                anyhow::bail!(
                    "security.transport.token_binding.require_client_fingerprint=true requires \
                     active built-in TLS so the fingerprint comes from an authenticated rustls \
                     peer certificate"
                );
            }
            if matches!(transport.tls.client_auth, ClientAuthMode::None) {
                anyhow::bail!(
                    "security.transport.token_binding.require_client_fingerprint=true requires \
                     security.transport.tls.client_auth to be `optional` or `require`"
                );
            }
        }
    } else if binding.require_client_fingerprint {
        anyhow::bail!(
            "security.transport.token_binding.require_client_fingerprint=true requires \
             security.transport.token_binding.enabled=true"
        );
    }
    Ok(())
}

/// Validate every setting that becomes live inside [`crate::server::EnhancedGameServer`].
///
/// Listener-owned CORS and TLS certificate-file admission stays in
/// [`validate_config_security`]. Zero operation budgets are deliberately valid
/// for direct library construction, where they provide deterministic
/// total-rejection policies and rejection-metric tests.
pub(crate) fn validate_constructor_inputs(
    server: &crate::server::ServerConfig,
    protocol: &super::ProtocolConfig,
    session: &super::SessionConfig,
    turn: &super::TurnConfig,
    transport: &super::TransportSecurityConfig,
    allowed_apps: &[super::AppRegistrationEntry],
    relay_types: &RelayTypeConfig,
    metrics: &super::MetricsConfig,
) -> anyhow::Result<()> {
    validate_runtime_inputs(
        &RuntimeServerValidation::from_runtime(server),
        protocol,
        session,
        turn,
        transport,
        allowed_apps,
        server.room_code_prefix.as_deref(),
        false,
        transport.tls.enabled && cfg!(feature = "tls"),
        relay_types,
        metrics,
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_runtime_inputs(
    server: &RuntimeServerValidation<'_>,
    protocol: &super::ProtocolConfig,
    session: &super::SessionConfig,
    turn: &super::TurnConfig,
    transport: &super::TransportSecurityConfig,
    allowed_apps: &[super::AppRegistrationEntry],
    room_code_prefix: Option<&str>,
    reject_zero_rate_budgets: bool,
    built_in_tls_active: bool,
    relay_types: &RelayTypeConfig,
    metrics: &super::MetricsConfig,
) -> anyhow::Result<()> {
    server.validate(protocol, reject_zero_rate_budgets)?;
    validate_app_registrations(allowed_apps)?;
    validate_token_binding(transport, built_in_tls_active)?;
    protocol.validate_room_code_generation(room_code_prefix)?;
    validate_relay_labels(relay_types)?;
    validate_room_code_frame_limits(
        protocol,
        server.max_message_size,
        server.max_outbound_message_size,
        relay_types,
        server.enable_reconnection,
    )?;
    session.validate()?;
    turn.validate()?;
    validate_metrics_cache_policy(metrics)?;
    Ok(())
}

/*
    These are necessary wire bounds, not maximum snapshot sizes. Even the
    shortest legal join needs two nonempty names. Every successful join
    returns the fixed RoomJoined fields and at least the joining player.
*/
const MIN_JOIN_ROOM_ENVELOPE_BYTES: usize =
    br#"{"type":"JoinRoom","data":{"game_name":"g","room_code":"","player_name":"p"}}"#.len();

fn reserved_room_joined_envelope(
    version: u16,
    relay_type: &str,
    enable_reconnection: bool,
    max_players: u8,
    compact_game_data: bool,
    game_data_codecs: bool,
) -> crate::protocol::ServerMessage {
    use crate::protocol::{
        LobbyState, PlayerId, PlayerInfo, RoomId, RoomJoinedPayload, ServerMessage,
    };
    ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
        room_id: RoomId::nil(),
        room_code: String::new(),
        player_id: PlayerId::nil(),
        game_name: "g".to_string(),
        /*
           Reserve the widest mandatory scalar values. Authority-disabled rooms
           carry three false values; configured capacity bounds its digit width.
           Finalized has the widest serialized lobby-state name.
        */
        max_players,
        supports_authority: false,
        current_players: vec![PlayerInfo {
            id: PlayerId::nil(),
            name: "p".to_string(),
            is_authority: false,
            is_ready: false,
            /*
               V2 keeps the timestamp. Reserve a signed year and nine fractional
               digits. V3 strips the timestamp from roster snapshots.
            */
            connected_at: (version < 3).then(|| {
                jiff::Timestamp::MIN
                    .checked_add(jiff::SignedDuration::from_nanos(1))
                    .unwrap_or(jiff::Timestamp::MIN)
            }),
            connection_info: None,
            /*
               V3 always carries both counters. Their widths can grow across
               room switches and prior relay traffic, so reserve their maxima.
            */
            epoch: (version >= 3).then_some(u32::MAX),
            seq: (version >= 3).then_some(u64::MAX),
            /*
               A compact v3 recipient also reads each member's sender index
               (#2049), and a codec recipient (#2057) also reads the member's
               codec ids and its format: reserve the widest values. Codecs
               need compact frames, so the codec switch implies the index.
            */
            sender_index: (version >= 3 && (compact_game_data || game_data_codecs))
                .then_some(u32::MAX),
            region_id: String::new(),
            game_data_codecs: (version >= 3 && game_data_codecs)
                .then(crate::protocol::compact::GameDataCodecSet::all),
            game_data_format: (version >= 3 && game_data_codecs)
                .then_some(crate::protocol::GameDataEncoding::MessagePack),
        }],
        is_authority: false,
        lobby_state: LobbyState::Finalized,
        ready_players: vec![],
        relay_type: relay_type.to_string(),
        current_spectators: vec![],
        ice_servers: vec![],
        /*
           ReconnectionToken mints Uuid::new_v4().to_string(): every token has
           the same canonical UUID width, with no JSON escaping expansion.
        */
        reconnection_token: (version >= 3 && enable_reconnection)
            .then(|| uuid::Uuid::nil().to_string()),
    }))
}

fn validate_room_code_frame_limits(
    protocol: &super::ProtocolConfig,
    inbound_cap: usize,
    outbound_cap: usize,
    relay_types: &RelayTypeConfig,
    enable_reconnection: bool,
) -> anyhow::Result<()> {
    /*
       A deployment must serve the mandatory single-player response for every
       accepted version and every configured label. Measure escaped JSON bytes,
       not string lengths. Optional roster entries and ICE data are not promised.
    */
    let mut outbound_envelope = 0;
    for version in protocol.min_protocol_version..=protocol.max_protocol_version {
        for label in std::iter::once(&relay_types.default_relay_type)
            .chain(relay_types.game_relay_mappings.values())
        {
            outbound_envelope = outbound_envelope.max(
                serde_json::to_vec(&reserved_room_joined_envelope(
                    version,
                    label,
                    enable_reconnection,
                    protocol.max_players_limit,
                    protocol.enable_compact_game_data,
                    protocol.enable_game_data_codecs,
                ))?
                .len(),
            );
        }
    }
    for (field, cap, envelope) in [
        (
            "security.max_message_size",
            inbound_cap,
            MIN_JOIN_ROOM_ENVELOPE_BYTES,
        ),
        (
            "security.max_outbound_message_size",
            outbound_cap,
            outbound_envelope,
        ),
    ] {
        if cap
            .checked_sub(envelope)
            .is_none_or(|available| protocol.room_code_length > available)
        {
            anyhow::bail!(
                "protocol.room_code_length ({}) plus the reserved {}-byte room envelope exceeds {} ({}); shorten the code or increase the frame cap",
                protocol.room_code_length, envelope, field, cap,
            );
        }
    }
    Ok(())
}

/// Validate the dashboard-cache policy the runtime would otherwise silently
/// rewrite.
///
/// `DashboardMetricsCache::new` floors `stale_after` at the refresh interval,
/// so a TTL below the refresh interval would silently invert the operator's
/// staleness policy (dashboard data kept "fresh" for a whole refresh period —
/// the opposite of what a tighter TTL asks for). That contradiction is rejected
/// here instead of being repaired in secret. The history window has a hard
/// memory bound of [`super::defaults::DASHBOARD_CACHE_HISTORY_MAX_SAMPLES`]
/// samples; a window wider than that bound is honored for its most recent
/// samples only, which is warned about rather than silently truncated.
fn validate_metrics_cache_policy(metrics: &super::MetricsConfig) -> anyhow::Result<()> {
    let refresh_secs = metrics.dashboard_cache_refresh_interval_secs.max(1);
    if metrics.dashboard_cache_ttl_secs < refresh_secs {
        anyhow::bail!(
            "metrics.dashboard_cache_ttl_secs ({}) must be >= \
             metrics.dashboard_cache_refresh_interval_secs ({refresh_secs}): the cache is \
             only as fresh as its refresh interval, so a tighter TTL would be silently \
             raised to the refresh interval at runtime; raise the TTL or lower the refresh \
             interval instead",
            metrics.dashboard_cache_ttl_secs
        );
    }
    let representable_window_secs = refresh_secs.saturating_mul(
        u64::try_from(super::defaults::DASHBOARD_CACHE_HISTORY_MAX_SAMPLES).unwrap_or(u64::MAX),
    );
    if metrics.dashboard_cache_history_window_secs > representable_window_secs {
        tracing::warn!(
            requested_window_secs = metrics.dashboard_cache_history_window_secs,
            representable_window_secs,
            max_samples = super::defaults::DASHBOARD_CACHE_HISTORY_MAX_SAMPLES,
            "metrics.dashboard_cache_history_window_secs exceeds the cache's bounded \
             history capacity; only the most recent representable window is retained"
        );
    }
    Ok(())
}

/// Validate the log-file rotation policy.
///
/// The runtime maps any `rotation` value other than the documented
/// `daily` / `hourly` / `never` (case-insensitively) to `DAILY`, so a typo such
/// as `"hourly "` or `"wekkly"` silently rotates on the daily schedule instead
/// of the intended one. Reject unknown values at startup rather than silently
/// repairing them.
fn validate_logging_policy(logging: &super::LoggingConfig) -> anyhow::Result<()> {
    match logging.rotation.to_lowercase().as_str() {
        "daily" | "hourly" | "never" => Ok(()),
        other => anyhow::bail!(
            "logging.rotation ({other:?}) must be one of \"daily\", \"hourly\", or \"never\" \
             (case-insensitive); any other value would silently fall back to daily rotation"
        ),
    }
}

/// Validate configuration security and warn about potential credential leaks
/// Check the origin-header gate (#1975) when it is on. The gate compares the
/// raw configured strings with the request header, so a padded or
/// non-header-safe secret would refuse every request.
fn validate_origin_gate(gate: &super::OriginGateConfig) -> anyhow::Result<()> {
    if !gate.enabled {
        // Without the gate, nothing proves that the header came from the
        // trusted proxy, so the server never reads it (#1993).
        if let Some(source) = gate.client_ip_source {
            anyhow::bail!(
                "security.origin_gate.client_ip_source is {source:?}, but the origin gate is off; \
                 the client address header is trusted only behind an enabled gate"
            );
        }
        return Ok(());
    }
    if axum::http::HeaderName::from_bytes(gate.header.as_bytes()).is_err() {
        anyhow::bail!(
            "security.origin_gate.header must be a valid HTTP header name, got {:?}",
            gate.header
        );
    }
    let Some(secret) = gate.secret.as_deref() else {
        anyhow::bail!(
            "security.origin_gate.secret must be set when the origin gate is enabled \
             (for example SIGNAL_FISH__SECURITY__ORIGIN_GATE__SECRET)"
        );
    };
    for (field, value) in [
        ("security.origin_gate.secret", Some(secret)),
        // An empty previous secret means none, as an empty environment
        // variable does after a rotation. The gate skips it the same way.
        (
            "security.origin_gate.previous_secret",
            gate.previous_secret
                .as_deref()
                .filter(|value| !value.is_empty()),
        ),
    ] {
        let Some(value) = value else {
            continue;
        };
        if value.trim().is_empty() {
            anyhow::bail!("{field} must not be empty when the origin gate is enabled");
        }
        if value.trim() != value {
            anyhow::bail!(
                "{field} must not carry leading or trailing whitespace: the gate compares the \
                 raw configured string, which a proxy cannot send in a header, so every \
                 request would be refused"
            );
        }
        // The gate reads the request header with `HeaderValue::to_str`, so
        // a secret must be text that a header can carry as-is. Check the
        // bytes here instead of relying on the `http` crate's rules.
        if !value
            .bytes()
            .all(|byte| byte == b' ' || byte.is_ascii_graphic())
        {
            anyhow::bail!(
                "{field} must contain only visible ASCII characters and spaces, as an HTTP \
                 header value does"
            );
        }
        if value.len() < 16 {
            eprintln!(
                "\nWARNING: {field} is very short ({} chars).\n\
                 Recommended: At least 32 characters.\n\
                 Generate a strong secret: openssl rand -hex 32\n",
                value.len()
            );
        }
    }
    for path in &gate.allowed_paths {
        if !is_request_path(path) {
            anyhow::bail!(
                "security.origin_gate.allowed_paths entries must be request paths (RFC 3986 \
                 absolute-path: '/' then unreserved, sub-delim, ':', '@' or %XX characters, \
                 with no query or fragment), got {path:?}"
            );
        }
    }
    Ok(())
}

/// True when `path` is an RFC 3986 `absolute-path`, the path form that a
/// request carries. The gate compares the request path exactly, so an entry
/// outside this grammar, such as one with a backslash or a broken `%XX`,
/// could never match a request.
fn is_request_path(path: &str) -> bool {
    let mut bytes = path.bytes();
    if bytes.next() != Some(b'/') {
        return false;
    }
    let hex = |bytes: &mut std::str::Bytes<'_>| bytes.next().is_some_and(|b| b.is_ascii_hexdigit());
    while let Some(byte) = bytes.next() {
        let valid = match byte {
            b'%' => hex(&mut bytes) && hex(&mut bytes),
            b'/' | b':' | b'@' | b'-' | b'.' | b'_' | b'~' => true,
            b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'=' => true,
            _ => byte.is_ascii_alphanumeric(),
        };
        if !valid {
            return false;
        }
    }
    true
}

pub fn validate_config_security(config: &Config) -> anyhow::Result<()> {
    let is_prod = is_production_mode();

    crate::security::OriginPolicy::parse(&config.security.cors_origins)?;
    validate_origin_gate(&config.security.origin_gate)?;

    // Validate metrics authentication
    if config.security.require_metrics_auth {
        let token_present = config
            .security
            .metrics_auth_token
            .as_ref()
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false);

        if !token_present {
            anyhow::bail!(
                "\nCRITICAL: Metrics authentication is enabled but no credentials are configured!\n\
                 ===================================================================\n\
                 Configure a shared bearer token:\n\
                 export SIGNAL_FISH__SECURITY__METRICS_AUTH_TOKEN=\"$(openssl rand -hex 32)\"\n\
                 \n\
                 To disable metrics auth (NOT recommended), set:\n\
                 export SIGNAL_FISH__SECURITY__REQUIRE_METRICS_AUTH=false\n\
                 ===================================================================\n"
            );
        }

        if let Some(token) = &config.security.metrics_auth_token {
            // The endpoint compares the raw configured string, while presence
            // and strength below are judged on the trimmed token; Bearer
            // header parsing strips padding, so a padded token would be
            // admitted and then strand every metrics request behind 401.
            if token.trim() != token {
                anyhow::bail!(
                    "security.metrics_auth_token must not carry leading or trailing whitespace: \
                     the endpoint compares the raw configured string, which Bearer clients \
                     cannot reliably present, so every metrics request would be rejected"
                );
            }
            if token.len() < 16 {
                eprintln!(
                    "\nWARNING: Metrics auth token is very short ({} chars).\n\
                     Recommended: At least 32 characters for security.\n\
                     Generate a strong token: openssl rand -hex 32\n",
                    token.len()
                );
            }
        }
    } else if is_prod {
        eprintln!(
            "\nSECURITY WARNING: Metrics Authentication Disabled in Production!\n\
             ===================================================================\n\
             Your /metrics endpoint is publicly accessible without authentication.\n\
             This exposes sensitive application data and usage statistics.\n\
             \n\
             To enable metrics authentication:\n\
             export SIGNAL_FISH__SECURITY__REQUIRE_METRICS_AUTH=true\n\
             export SIGNAL_FISH__SECURITY__METRICS_AUTH_TOKEN=\"$(openssl rand -hex 32)\"\n\
             ===================================================================\n"
        );
    }

    if let Some(error) = core_runtimes_error(
        config.server.core_runtimes,
        cfg!(feature = "core-runtimes"),
        cfg!(target_os = "linux"),
    ) {
        anyhow::bail!(error);
    }

    // TLS validation
    if config.security.transport.tls.enabled {
        if !cfg!(feature = "tls") {
            anyhow::bail!(
                "security.transport.tls.enabled=true requires a binary compiled with the `tls` \
                 Cargo feature; this binary cannot serve HTTPS (rebuild with `--features tls`)"
            );
        }
        let tls = &config.security.transport.tls;
        if let Some(error) =
            crypto_provider_error(tls.crypto_provider, cfg!(feature = "tls-aws-lc-rs"))
        {
            anyhow::bail!(error);
        }
        // The TLS loader reads each configured path verbatim, so admission
        // must check the exact file the server would load, not its trimmed
        // view; a padded path would pass the existence check below and then
        // fail startup (or load a different file) with no diagnostic link.
        for (field, raw) in [
            (
                "security.transport.tls.certificate_path",
                tls.certificate_path.as_deref(),
            ),
            (
                "security.transport.tls.private_key_path",
                tls.private_key_path.as_deref(),
            ),
            (
                "security.transport.tls.client_ca_cert_path",
                tls.client_ca_cert_path.as_deref(),
            ),
        ] {
            if raw.is_some_and(|path| path.trim() != path) {
                anyhow::bail!(
                    "{field} must not carry leading or trailing whitespace: the configured path \
                     is read verbatim, so the trimmed path validation checks is not the file the \
                     server would load"
                );
            }
        }
        let cert_path = tls
            .certificate_path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "security.transport.tls.certificate_path must be provided when TLS is enabled"
                )
            })?;
        if !Path::new(cert_path).exists() {
            anyhow::bail!("TLS certificate file not found at {cert_path}");
        }

        let key_path = tls
            .private_key_path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "security.transport.tls.private_key_path must be provided when TLS is enabled"
                )
            })?;
        if !Path::new(key_path).exists() {
            anyhow::bail!("TLS private key file not found at {key_path}");
        }

        if matches!(tls.client_auth, ClientAuthMode::None) {
            // client_auth none never loads the CA bundle; a configured path is
            // dead security config that falsely suggests a pinned trust anchor.
            if tls
                .client_ca_cert_path
                .as_deref()
                .is_some_and(|path| !path.trim().is_empty())
            {
                anyhow::bail!(
                    "security.transport.tls.client_ca_cert_path is configured but client_auth is \
                     none: the CA bundle would never be loaded"
                );
            }
        } else {
            let ca_path = tls
                .client_ca_cert_path
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "security.transport.tls.client_ca_cert_path must be set when client_auth \
                         is {}",
                        tls.client_auth
                    )
                })?;
            if !Path::new(ca_path).exists() {
                anyhow::bail!("Client CA bundle not found at {ca_path}");
            }
        }
    }

    // Optional tenant connect-token verification (issue #517): when the
    // block is present, the verification key must parse now so a bad key is
    // a startup (or SIGHUP-reload) error, never a silently keyless server.
    if let Some(connect_token) = &config.security.connect_token {
        use crate::security::connect_token::ConnectTokenVerifier;
        ConnectTokenVerifier::from_encoded_key(&connect_token.public_key).map_err(|error| {
            anyhow::anyhow!("security.connect_token validation failed: {error}")
        })?;
    }

    // Per-app tenant-credential enforcement (issue #574): an entry that
    // requires tokens with no verification key configured is dead config —
    // enforcement would refuse every handshake for that app with no remedy.
    // The global `required` flag lives inside the connect_token block, so it
    // cannot exist without a key; the key parse above already rejects it.
    if config.security.connect_token.is_none()
        && config
            .security
            .allowed_apps
            .iter()
            .any(|app| app.require_connect_token == Some(true))
    {
        anyhow::bail!(
            "security.allowed_apps contains an entry with require_connect_token=true, but no \
             verification key is configured: add security.connect_token.public_key (or \
             public_key_path) so the requirement can ever be satisfied"
        );
    }

    // The same constructor-owned projection is checked by
    // `EnhancedGameServer::new`; production additionally rejects zero operation
    // budgets, which remain a deliberate direct-library testing policy.
    validate_runtime_inputs(
        &RuntimeServerValidation::from_loaded(config),
        &config.protocol,
        &config.session,
        &config.turn,
        &config.security.transport,
        &config.security.allowed_apps,
        config.server.room_code_prefix.as_deref(),
        true,
        built_in_tls_active(config, cfg!(feature = "tls")),
        &config.relay_types,
        &config.metrics,
    )?;
    validate_logging_policy(&config.logging)
}

/// Whether startup should warn that signaling is not TLS-terminated while the
/// server is actively brokering WebRTC.
///
/// Production requires `wss://` for signaling because DTLS
/// fingerprints travel inside the SDP that `Signal` relays: a plaintext `ws://`
/// signaling path lets an on-path attacker substitute fingerprints and
/// man-in-the-middle the "encrypted" peer connections. The condition is
/// TURN-specific (`turn.enabled`) because that is the deployment signal that
/// this server is brokering real WebRTC sessions. This is deliberately a
/// warning, never a hard error: terminating TLS at a reverse proxy (where
/// `security.transport.tls.enabled` stays `false`) is the most common
/// production deployment and is perfectly safe.
#[must_use]
pub fn should_warn_missing_signaling_tls(config: &Config) -> bool {
    config.turn.enabled && !built_in_tls_active(config, cfg!(feature = "tls"))
}

/// Whether optional token binding runs without an effective TLS listener.
///
/// Token binding's connection key is derived from the WebSocket handshake key
/// plus a server challenge; over plaintext `ws://` both inputs travel in
/// cleartext, so any passive observer can derive the key and forge proofs. In
/// that deployment the proofs provide replay *ordering* only, not
/// authentication. `required=true` already fails closed without built-in TLS,
/// so this warns exactly for the remaining degenerate combination:
/// `enabled=true, required=false`, no effective TLS. Like the TURN warning it
/// stays advisory because reverse-proxy TLS termination keeps `tls.enabled`
/// `false` while the wire is still encrypted.
#[must_use]
pub fn should_warn_unauthenticated_token_binding(config: &Config) -> bool {
    should_warn_unauthenticated_token_binding_with(config, cfg!(feature = "tls"))
}

/// [`should_warn_unauthenticated_token_binding`] with the compile flag made
/// explicit, so tests can drive the real predicate across both build modes.
fn should_warn_unauthenticated_token_binding_with(
    config: &Config,
    tls_feature_compiled: bool,
) -> bool {
    config.security.transport.token_binding.enabled
        && !config.security.transport.token_binding.required
        && !built_in_tls_active(config, tls_feature_compiled)
}

fn built_in_tls_active(config: &Config, tls_feature_compiled: bool) -> bool {
    config.security.transport.tls.enabled && tls_feature_compiled
}

/// The startup error for a crypto provider that this binary lacks (#2041),
/// with the compile flag made explicit so tests cover both build modes.
fn crypto_provider_error(
    provider: TlsCryptoProvider,
    aws_lc_rs_compiled: bool,
) -> Option<&'static str> {
    match provider {
        TlsCryptoProvider::AwsLcRs if !aws_lc_rs_compiled => Some(
            "security.transport.tls.crypto_provider=\"aws-lc-rs\" requires a binary compiled \
             with the `tls-aws-lc-rs` Cargo feature (rebuild with `--features tls-aws-lc-rs`)",
        ),
        TlsCryptoProvider::Ring | TlsCryptoProvider::AwsLcRs => None,
    }
}

/// The startup error for per-CPU runtimes that this binary cannot run
/// (#2127), with the build made explicit so tests cover every build.
fn core_runtimes_error(enabled: bool, compiled: bool, linux: bool) -> Option<&'static str> {
    if !enabled {
        None
    } else if !compiled {
        Some(
            "server.core_runtimes=true requires a binary compiled with the `core-runtimes` \
             Cargo feature (rebuild with `--features core-runtimes`)",
        )
    } else if !linux {
        Some(
            "server.core_runtimes=true requires Linux: other systems do not spread new \
             connections over listeners that share a port",
        )
    } else {
        None
    }
}

/// Whether every independent liveness mechanism is disabled at once.
///
/// Three knobs each legitimately disable one dead-peer reaping mechanism:
/// `server.ping_timeout = 0` disables the activity reaper,
/// `websocket.idle_timeout_secs = 0` disables the socket idle deadline, and
/// `websocket.server_ping_interval_secs = 0` disables the transport Ping
/// probes. Each is supportable alone (short-lived test deployments, trusted
/// networks), but the combination leaves a silently-dead peer — power loss,
/// NAT drop without RST — holding its connection entry, per-IP slot, and room
/// seat until a write fails, with no liveness signal at all. Advisory only:
/// nothing in the combination is invalid configuration.
#[must_use]
pub fn should_warn_all_liveness_disabled(config: &Config) -> bool {
    config.server.ping_timeout == 0
        && config.websocket.idle_timeout_secs == 0
        && config.websocket.server_ping_interval_secs == 0
}

/// The disabled security gates that startup should warn about, as
/// human-readable lines (issue #515).
///
/// Both gates are fail-closed in the compiled defaults, but each is
/// legitimately disabled for local development; the risk is a hosted
/// deployment that inherits the open posture invisibly — the exact
/// failure mode the shipped image used to hard-code via ENV defaults
/// (#515). One warn-level line per disabled gate makes the effective
/// posture visible in `docker logs` at startup, next to the TLS and
/// liveness warnings. Advisory only: open mode is valid configuration.
///
/// Empty when every gate is enabled (the secure posture is then reported
/// by the startup info line in `main.rs` instead).
#[must_use]
pub fn security_posture_warnings(config: &Config) -> Vec<String> {
    let mut warnings = Vec::new();
    if !config.security.enforce_app_id_allowlist {
        warnings.push(
            "App-ID allowlist enforcement is disabled: any WebSocket client may connect \
             and act under any self-declared app label (accounting only, no tenant \
             isolation). Acceptable for local development; hosted or multi-tenant \
             deployments should enable security.enforce_app_id_allowlist."
                .to_string(),
        );
    }
    if !config.security.require_metrics_auth {
        warnings.push(
            "Metrics endpoints are unauthenticated: operational data (room and \
             connection counts, per-app metrics) is world-readable. Acceptable for \
             local development; hosted deployments should enable \
             security.require_metrics_auth."
                .to_string(),
        );
    }
    warnings
}

/// Detect if we're running in production mode.
///
/// Checks for `SIGNAL_FISH_PRODUCTION` or generic `PRODUCTION` / `PROD` environment variables.
pub fn is_production_mode() -> bool {
    use std::env;

    // Check explicit Signal Fish environment variable
    if let Ok(mode) = env::var("SIGNAL_FISH__ENVIRONMENT") {
        return mode.to_lowercase() == "production" || mode.to_lowercase() == "prod";
    }

    // Check well-known production indicators
    env::var("SIGNAL_FISH_PRODUCTION").is_ok()
        || env::var("PRODUCTION").is_ok()
        || env::var("PROD").is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppRegistrationEntry, RelayTypeConfig};
    use std::collections::HashMap;

    /// Truth table for the TURN-without-TLS startup warning: it fires exactly
    /// when the server brokers WebRTC (`turn.enabled`) without an effective
    /// built-in TLS listener. Configuration alone must not hide the warning
    /// when the binary was compiled without the `tls` feature.
    #[test]
    fn signaling_tls_warning_fires_only_for_turn_without_tls() {
        let cases = [
            (false, false, false, false),
            (false, true, false, false),
            (true, false, false, true),
            (true, true, false, true),
            (true, true, true, false),
        ];
        for (turn_enabled, tls_enabled, tls_feature_compiled, expected) in cases {
            let mut config = Config::default();
            config.turn.enabled = turn_enabled;
            config.security.transport.tls.enabled = tls_enabled;
            assert_eq!(
                turn_enabled && !built_in_tls_active(&config, tls_feature_compiled),
                expected,
                "turn.enabled={turn_enabled}, tls.enabled={tls_enabled}, \
                 tls_feature_compiled={tls_feature_compiled}"
            );
        }
    }

    /// Truth table for the optional-token-binding-without-TLS startup
    /// warning: it fires exactly when binding is enabled but optional while no
    /// effective built-in TLS listener exists — the only combination where
    /// proofs degrade to replay ordering without authentication.
    #[test]
    fn unauthenticated_token_binding_warning_fires_only_for_optional_binding_without_tls() {
        let cases = [
            // (binding_enabled, binding_required, tls_enabled, tls_feature_compiled, expected)
            (false, false, false, false, false),
            (false, true, false, true, false),
            (true, true, false, false, false),
            (true, true, true, true, false),
            (true, false, false, false, true),
            (true, false, false, true, true),
            (true, false, true, true, false),
        ];
        for (binding_enabled, binding_required, tls_enabled, tls_feature_compiled, expected) in
            cases
        {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.security.transport.token_binding.enabled = binding_enabled;
            config.security.transport.token_binding.required = binding_required;
            config.security.transport.tls.enabled = tls_enabled;
            assert_eq!(
                should_warn_unauthenticated_token_binding_with(&config, tls_feature_compiled),
                expected,
                "binding.enabled={binding_enabled}, binding.required={binding_required}, \
                 tls.enabled={tls_enabled}, tls_feature_compiled={tls_feature_compiled}"
            );
        }
    }

    /// Truth table for the all-liveness-disabled startup warning: it fires
    /// exactly when all three independent dead-peer reaping mechanisms are
    /// disabled together; each knob alone must stay warning-free.
    #[test]
    fn all_liveness_disabled_warning_fires_only_for_the_full_combination() {
        // (ping_timeout, idle_timeout_secs, server_ping_interval_secs, expected)
        let cases = [
            (30, 300, 10, false),
            (0, 300, 10, false),
            (30, 0, 10, false),
            (30, 300, 0, false),
            (0, 0, 10, false),
            (0, 300, 0, false),
            (30, 0, 0, false),
            (0, 0, 0, true),
        ];
        for (ping_timeout, idle_timeout_secs, server_ping_interval_secs, expected) in cases {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.server.ping_timeout = ping_timeout;
            config.websocket.idle_timeout_secs = idle_timeout_secs;
            config.websocket.server_ping_interval_secs = server_ping_interval_secs;
            assert_eq!(
                should_warn_all_liveness_disabled(&config),
                expected,
                "ping_timeout={ping_timeout}, idle_timeout_secs={idle_timeout_secs}, \
                 server_ping_interval_secs={server_ping_interval_secs}"
            );
        }
    }

    /// Truth table for the security-posture startup warnings (#515): each
    /// disabled gate contributes exactly one line naming it, and the secure
    /// posture produces none.
    #[test]
    fn security_posture_warnings_name_exactly_the_disabled_gates() {
        // (allowlist_enforced, metrics_auth_required, expected gate names)
        let cases = [
            (true, true, Vec::new()),
            (false, true, vec!["App-ID allowlist"]),
            (true, false, vec!["Metrics endpoints"]),
            (false, false, vec!["App-ID allowlist", "Metrics endpoints"]),
        ];
        for (allowlist_enforced, metrics_auth_required, expected_gates) in cases {
            let mut config = Config::default();
            config.security.enforce_app_id_allowlist = allowlist_enforced;
            config.security.require_metrics_auth = metrics_auth_required;

            let warnings = security_posture_warnings(&config);
            assert_eq!(
                warnings.len(),
                expected_gates.len(),
                "allowlist_enforced={allowlist_enforced}, \
                 metrics_auth_required={metrics_auth_required}: {warnings:?}"
            );
            for (warning, gate) in warnings.iter().zip(&expected_gates) {
                assert!(
                    warning.contains(gate),
                    "warning must name the disabled gate ({gate}): {warning}"
                );
            }
        }
    }

    #[cfg(not(feature = "tls"))]
    #[test]
    fn tls_enabled_is_rejected_when_the_binary_lacks_tls_support() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.transport.tls.enabled = true;

        let error = validate_config_security(&config)
            .expect_err("a non-TLS binary must never accept an HTTPS configuration");
        assert!(error
            .to_string()
            .contains("compiled with the `tls` Cargo feature"));
    }

    #[cfg(not(feature = "tls"))]
    #[test]
    fn client_fingerprint_binding_is_rejected_without_tls_support() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.transport.token_binding.enabled = true;
        config.security.transport.token_binding.required = true;
        config
            .security
            .transport
            .token_binding
            .require_client_fingerprint = true;

        let error = validate_config_security(&config)
            .expect_err("a binary without TLS cannot derive authenticated certificate identity");
        assert!(error.to_string().contains("requires active built-in TLS"));
    }

    #[test]
    fn required_token_binding_cannot_be_disabled() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.transport.token_binding.required = true;

        let error = validate_config_security(&config)
            .expect_err("required token binding must not be disabled");
        assert!(error
            .to_string()
            .contains("requires security.transport.token_binding.enabled=true"));
    }

    #[test]
    fn enabled_token_binding_rejects_reserved_non_v2_subprotocols() {
        for subprotocol in [
            "signalfish.tokenbinding.v1",
            "Signalfish.TokenBinding.V2",
            "signalfish.tokenbinding.v3",
        ] {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.security.transport.token_binding.enabled = true;
            config.security.transport.token_binding.subprotocol = subprotocol.to_string();

            let error = validate_config_security(&config)
                .expect_err("reserved protocol versions must match the v2 wire contract");
            assert!(error.to_string().contains("reserved protocol namespace"));
            assert!(error.to_string().contains("signalfish.tokenbinding.v2"));
        }
    }

    #[test]
    fn enabled_token_binding_rejects_whitespace_padded_subprotocols() {
        for subprotocol in [
            " example.game.token-binding",
            "example.game.token-binding ",
            " signalfish.tokenbinding.v2 ",
        ] {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.security.transport.token_binding.enabled = true;
            config.security.transport.token_binding.subprotocol = subprotocol.to_string();

            let error = validate_config_security(&config)
                .expect_err("a padded subprotocol can never match a client offer");
            assert!(
                error.to_string().contains("leading or trailing whitespace"),
                "unexpected error for {subprotocol:?}: {error}"
            );
        }
    }

    #[test]
    fn enabled_token_binding_rejects_invalid_subprotocol_tokens() {
        for subprotocol in [
            "game,binding",
            "game binding",
            "game\tbinding",
            "game\nbinding",
            "game\rbinding",
            "game\0binding",
            "game\u{7f}binding",
            "game.绑定",
            "game(binding)",
            "game<binding>",
            "game@binding",
            "game;binding",
            "game:binding",
            "game\\binding",
            "game\"binding",
            "game/binding",
            "game[binding]",
            "game?binding",
            "game=binding",
            "game{binding}",
        ] {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.security.transport.token_binding.enabled = true;
            config.security.transport.token_binding.subprotocol = subprotocol.to_string();

            let error = validate_config_security(&config)
                .expect_err("WebSocket subprotocols must be HTTP tokens");
            assert!(
                error.to_string().contains("must be a valid HTTP token"),
                "unexpected error for {subprotocol:?}: {error}"
            );
            assert!(
                !error.to_string().contains(subprotocol),
                "invalid token must not be echoed into diagnostics: {subprotocol:?}"
            );
        }
    }

    // Regression #895: each Latin-1 code point exercises an admitted ASCII
    // byte or a rejected control/separator/non-ASCII character in an alias.
    #[test]
    fn token_binding_subprotocol_admission_covers_every_byte_class() {
        const TOKEN_CHARACTERS: &str =
            "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!#$%&'*+-.^_`|~";
        for byte in u8::MIN..=u8::MAX {
            let character = char::from(byte);
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.security.transport.token_binding.enabled = true;
            config.security.transport.token_binding.subprotocol = format!("game{character}binding");

            let result = validate_config_security(&config);
            assert_eq!(
                result.is_ok(),
                TOKEN_CHARACTERS.contains(character),
                "wrong subprotocol admission for byte class {byte:#04x}: {result:?}"
            );
        }
    }

    #[test]
    fn token_binding_subprotocol_alias_and_disabled_legacy_value_remain_compatible() {
        for (enabled, subprotocol) in [
            (true, "signalfish.tokenbinding.v2"),
            (true, "example.game.token-binding"),
            (true, "AZaz09!#$%&'*+-.^_`|~"),
            (false, "signalfish.tokenbinding.v1"),
            (false, "game,binding\n绑定"),
        ] {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.security.transport.token_binding.enabled = enabled;
            config.security.transport.token_binding.subprotocol = subprotocol.to_string();
            assert!(
                validate_config_security(&config).is_ok(),
                "enabled={enabled}, subprotocol={subprotocol}"
            );
        }
    }

    #[cfg(feature = "tls")]
    #[test]
    fn client_fingerprint_binding_accepts_optional_or_required_mtls() {
        for client_auth in [ClientAuthMode::Optional, ClientAuthMode::Require] {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.security.transport.tls.enabled = true;
            config.security.transport.tls.certificate_path =
                Some("tests/fixtures/tls/cert.pem".to_string());
            config.security.transport.tls.private_key_path =
                Some("tests/fixtures/tls/key.pem".to_string());
            config.security.transport.tls.client_ca_cert_path =
                Some("tests/fixtures/tls/cert.pem".to_string());
            config.security.transport.tls.client_auth = client_auth;
            config.security.transport.token_binding.enabled = true;
            config.security.transport.token_binding.required = true;
            config
                .security
                .transport
                .token_binding
                .require_client_fingerprint = true;

            let result = validate_config_security(&config);
            assert!(
                result.is_ok(),
                "{client_auth:?} mTLS must support verified fingerprint binding: {result:?}"
            );
        }
    }

    #[cfg(feature = "tls")]
    #[test]
    fn client_fingerprint_binding_rejects_disabled_client_auth() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.transport.tls.enabled = true;
        config.security.transport.tls.certificate_path =
            Some("tests/fixtures/tls/cert.pem".to_string());
        config.security.transport.tls.private_key_path =
            Some("tests/fixtures/tls/key.pem".to_string());
        config.security.transport.token_binding.enabled = true;
        config.security.transport.token_binding.required = true;
        config
            .security
            .transport
            .token_binding
            .require_client_fingerprint = true;

        let error = validate_config_security(&config)
            .expect_err("client-auth none cannot produce a peer certificate");
        assert!(error.to_string().contains("client_auth"));
    }

    #[test]
    fn client_fingerprint_binding_requires_token_binding() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config
            .security
            .transport
            .token_binding
            .require_client_fingerprint = true;

        let error = validate_config_security(&config)
            .expect_err("fingerprint binding has no effect while token binding is disabled");
        assert!(error.to_string().contains("token_binding.enabled=true"));
    }

    #[test]
    fn padded_metrics_auth_token_is_rejected_instead_of_admitted_but_unusable() {
        // Admission decides presence and strength on the trimmed token while
        // the metrics endpoint compares the raw string; a padded token would
        // be admitted and then strand every metrics request behind 401.
        let mut config = Config::default();
        config.security.require_metrics_auth = true;
        config.security.metrics_auth_token =
            Some("  abcdef0123456789abcdef0123456789  ".to_string());

        let error = validate_config_security(&config).expect_err(
            "Bearer clients cannot reliably present a padded token, so admission would strand \
             every metrics request behind 401",
        );
        assert!(
            error
                .to_string()
                .contains("must not carry leading or trailing whitespace"),
            "unexpected error: {error}"
        );

        config.security.metrics_auth_token = Some("abcdef0123456789abcdef0123456789".to_string());
        assert!(
            validate_config_security(&config).is_ok(),
            "the unpadded token is the real credential and must be admitted"
        );
    }

    fn origin_gate_config(secret: Option<&str>) -> Config {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.origin_gate.enabled = true;
        config.security.origin_gate.secret = secret.map(str::to_owned);
        config
    }

    #[test]
    fn a_disabled_origin_gate_needs_no_secret() {
        let mut config = origin_gate_config(None);
        config.security.origin_gate.enabled = false;
        assert!(validate_config_security(&config).is_ok());
    }

    #[test]
    fn a_client_ip_source_needs_the_enabled_gate() {
        let mut config = origin_gate_config(Some("abcdef0123456789abcdef0123456789"));
        config.security.origin_gate.client_ip_source =
            Some(crate::config::ClientIpSource::CloudfrontViewerAddress);
        assert!(validate_config_security(&config).is_ok());
        config.security.origin_gate.enabled = false;
        let error = validate_config_security(&config)
            .expect_err("a source without the gate must fail startup")
            .to_string();
        assert!(error.contains("client_ip_source"), "{error}");
    }

    #[test]
    fn origin_gate_allowed_paths_must_be_request_paths() {
        let mut config = origin_gate_config(Some("abcdef0123456789abcdef0123456789"));
        config.security.origin_gate.allowed_paths = vec![
            "/v2/health".to_owned(),
            "/v2/ws".to_owned(),
            "/v3/ws".to_owned(),
        ];
        assert!(validate_config_security(&config).is_ok());
        for good in ["/", "/v2/ws", "/a%2Fb", "/a~b_c.d-e", "/a:b@c!$&'()*+,;="] {
            config.security.origin_gate.allowed_paths = vec![good.to_owned()];
            assert!(validate_config_security(&config).is_ok(), "{good:?}");
        }
        for bad in [
            "v2/ws",
            "",
            "/v2/ws?x=1",
            "/v2/ws#x",
            "/v2 ws",
            "/v2/\u{e9}",
            "/v2\\ws",
            "/v2/%",
            "/v2/%4",
            "/v2/%zz",
            "/v2/\"ws\"",
        ] {
            config.security.origin_gate.allowed_paths = vec![bad.to_owned()];
            let error = validate_config_security(&config)
                .expect_err("an unusable allowed path must fail startup")
                .to_string();
            assert!(error.contains("allowed_paths"), "{bad:?}: {error}");
        }
    }

    #[test]
    fn an_empty_previous_origin_secret_means_none() {
        let mut config = origin_gate_config(Some("abcdef0123456789abcdef0123456789"));
        config.security.origin_gate.previous_secret = Some(String::new());
        assert!(validate_config_security(&config).is_ok());
    }

    #[test]
    fn an_enabled_origin_gate_accepts_a_clean_secret() {
        let mut config = origin_gate_config(Some("abcdef0123456789abcdef0123456789"));
        config.security.origin_gate.previous_secret =
            Some("0123456789abcdef0123456789abcdef".to_owned());
        assert!(validate_config_security(&config).is_ok());
    }

    #[test]
    fn an_enabled_origin_gate_refuses_an_unusable_secret_or_header() {
        let clean = "abcdef0123456789abcdef0123456789";
        let cases: [(&str, Config); 7] = [
            ("must be set", origin_gate_config(None)),
            ("must not be empty", origin_gate_config(Some("  "))),
            (
                "must not carry leading or trailing whitespace",
                origin_gate_config(Some(" abcdef0123456789abcdef0123456789")),
            ),
            (
                "visible ASCII",
                origin_gate_config(Some("abcdef0123456789\u{e9}bcdef0123456789")),
            ),
            (
                "visible ASCII",
                origin_gate_config(Some("abcdef0123456789\tabcdef0123456789")),
            ),
            ("valid HTTP header name", {
                let mut config = origin_gate_config(Some(clean));
                config.security.origin_gate.header = "x origin".to_owned();
                config
            }),
            ("previous_secret must not carry", {
                let mut config = origin_gate_config(Some(clean));
                config.security.origin_gate.previous_secret = Some(format!("{clean}\n"));
                config
            }),
        ];
        for (expected, config) in cases {
            let error = validate_config_security(&config)
                .expect_err("an unusable origin gate must fail startup")
                .to_string();
            assert!(
                error.contains(expected),
                "expected {expected:?} in: {error}"
            );
        }
    }

    #[cfg(feature = "tls")]
    fn base_tls_config() -> Config {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.transport.tls.enabled = true;
        config.security.transport.tls.certificate_path =
            Some("tests/fixtures/tls/cert.pem".to_string());
        config.security.transport.tls.private_key_path =
            Some("tests/fixtures/tls/key.pem".to_string());
        config
    }

    #[cfg(feature = "tls")]
    #[test]
    fn padded_tls_paths_are_rejected_so_admission_checks_the_loaded_file() {
        // Validation checked the trimmed path while the TLS loader reads the
        // configured path verbatim; a padded path would pass admission and
        // then fail startup against a file admission never verified.
        let mut config = base_tls_config();
        config.security.transport.tls.certificate_path =
            Some(" tests/fixtures/tls/cert.pem ".to_string());
        let error = validate_config_security(&config)
            .expect_err("a padded certificate path would dodge the existence check");
        assert!(
            error
                .to_string()
                .contains("must not carry leading or trailing whitespace"),
            "unexpected error: {error}"
        );

        let mut config = base_tls_config();
        config.security.transport.tls.private_key_path =
            Some(" tests/fixtures/tls/key.pem ".to_string());
        let error = validate_config_security(&config)
            .expect_err("a padded private-key path would dodge the existence check");
        assert!(
            error
                .to_string()
                .contains("must not carry leading or trailing whitespace"),
            "unexpected error: {error}"
        );

        let mut config = base_tls_config();
        config.security.transport.tls.client_auth = ClientAuthMode::Optional;
        config.security.transport.tls.client_ca_cert_path =
            Some(" tests/fixtures/tls/cert.pem ".to_string());
        let error = validate_config_security(&config)
            .expect_err("a padded CA path would dodge the existence check");
        assert!(
            error
                .to_string()
                .contains("must not carry leading or trailing whitespace"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn core_runtimes_need_linux_and_their_cargo_feature() {
        for (compiled, linux) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(core_runtimes_error(false, compiled, linux), None);
        }
        assert_eq!(core_runtimes_error(true, true, true), None);
        let not_compiled = core_runtimes_error(true, false, true).expect("no feature");
        assert!(not_compiled.contains("`core-runtimes`"), "{not_compiled}");
        let not_linux = core_runtimes_error(true, true, false).expect("not Linux");
        assert!(not_linux.contains("requires Linux"), "{not_linux}");

        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.server.core_runtimes = true;
        let result = validate_config_security(&config).map_err(|error| error.to_string());
        let expected = core_runtimes_error(
            true,
            cfg!(feature = "core-runtimes"),
            cfg!(target_os = "linux"),
        );
        assert_eq!(result.err().as_deref(), expected);
    }

    #[test]
    fn aws_lc_rs_needs_its_cargo_feature_and_ring_never_does() {
        // #2041: the predicate itself, in both build modes.
        assert_eq!(crypto_provider_error(TlsCryptoProvider::Ring, false), None);
        assert_eq!(crypto_provider_error(TlsCryptoProvider::Ring, true), None);
        assert_eq!(
            crypto_provider_error(TlsCryptoProvider::AwsLcRs, true),
            None
        );
        let error = crypto_provider_error(TlsCryptoProvider::AwsLcRs, false)
            .expect("aws-lc-rs without its feature must be refused");
        assert!(error.contains("`tls-aws-lc-rs` Cargo feature"), "{error}");
    }

    #[cfg(feature = "tls")]
    #[test]
    fn startup_refuses_aws_lc_rs_only_when_the_binary_lacks_it() {
        let mut config = base_tls_config();
        config.security.transport.tls.crypto_provider = TlsCryptoProvider::AwsLcRs;
        let result = validate_config_security(&config);
        if cfg!(feature = "tls-aws-lc-rs") {
            assert!(result.is_ok(), "aws-lc-rs is compiled in: {result:?}");
        } else {
            let error = result.expect_err("aws-lc-rs is not compiled in");
            assert!(
                error.to_string().contains("`tls-aws-lc-rs` Cargo feature"),
                "unexpected error: {error}"
            );
        }
    }

    #[cfg(feature = "tls")]
    #[test]
    fn client_ca_bundle_is_rejected_when_client_auth_is_none() {
        // client_auth none never loads the CA bundle, so a configured path is
        // dead security config: the operator believes a trust anchor is pinned.
        let mut config = base_tls_config();
        config.security.transport.tls.client_ca_cert_path =
            Some("tests/fixtures/tls/cert.pem".to_string());

        let error = validate_config_security(&config)
            .expect_err("a CA bundle under client_auth none would never be loaded or enforced");
        assert!(
            error
                .to_string()
                .contains("client_ca_cert_path is configured but client_auth is none"),
            "unexpected error: {error}"
        );

        config.security.transport.tls.client_ca_cert_path = None;
        assert!(
            validate_config_security(&config).is_ok(),
            "client_auth none without a CA path stays valid"
        );
    }

    #[test]
    fn relay_labels_must_stay_blank_free_log_safe_and_bounded() {
        // Relay labels are echoed verbatim into room/peer protocol metadata;
        // an absurd label could push every room-state payload past the
        // outbound frame cap and disconnect recipients, so they are admitted
        // under the same log-safe grammar as app IDs.
        let oversized = "a".repeat(crate::auth::MAX_APP_ID_LENGTH + 1);
        let cases: &[(&str, RelayTypeConfig, &str)] = &[
            (
                "blank default label",
                RelayTypeConfig {
                    default_relay_type: "   ".to_string(),
                    ..RelayTypeConfig::default()
                },
                "must not be blank",
            ),
            (
                "control-character default label",
                RelayTypeConfig {
                    default_relay_type: "matchbox\n".to_string(),
                    ..RelayTypeConfig::default()
                },
                "control characters or exceeds",
            ),
            (
                "oversized default label",
                RelayTypeConfig {
                    default_relay_type: oversized.clone(),
                    ..RelayTypeConfig::default()
                },
                "control characters or exceeds",
            ),
            (
                "control-character mapping label",
                RelayTypeConfig {
                    game_relay_mappings: HashMap::from([(
                        "Chess".to_string(),
                        "unity\nnetcode".to_string(),
                    )]),
                    ..RelayTypeConfig::default()
                },
                "control characters or exceeds",
            ),
            (
                "control-character game key",
                RelayTypeConfig {
                    game_relay_mappings: HashMap::from([(
                        "Chess\n".to_string(),
                        "unity_netcode".to_string(),
                    )]),
                    ..RelayTypeConfig::default()
                },
                "game key with control characters or exceeding",
            ),
            (
                "blank game key",
                RelayTypeConfig {
                    game_relay_mappings: HashMap::from([(
                        "   ".to_string(),
                        "unity_netcode".to_string(),
                    )]),
                    ..RelayTypeConfig::default()
                },
                "blank game key",
            ),
        ];
        for (description, relay, expected_fragment) in cases {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.relay_types = relay.clone();

            let Err(error) = validate_config_security(&config) else {
                panic!("{description}: must be rejected at admission");
            };
            assert!(
                error.to_string().contains(expected_fragment),
                "{description}: expected {expected_fragment:?}, got {error}"
            );
        }

        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.relay_types = RelayTypeConfig {
            default_relay_type: "matchbox".to_string(),
            game_relay_mappings: HashMap::from([(
                "Chess".to_string(),
                "unity_netcode".to_string(),
            )]),
        };
        assert!(
            validate_config_security(&config).is_ok(),
            "log-safe relay labels must be admitted"
        );
    }

    #[test]
    fn client_fingerprint_binding_requires_mandatory_subprotocol() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.transport.token_binding.enabled = true;
        config
            .security
            .transport
            .token_binding
            .require_client_fingerprint = true;

        let error = validate_config_security(&config)
            .expect_err("a client must not opt out of configured fingerprint binding");
        assert!(error.to_string().contains("token_binding.required=true"));
        assert!(error.to_string().contains("omitting the subprotocol"));
    }

    /// The warning predicate must not be affected by unrelated security knobs.
    #[test]
    fn signaling_tls_warning_ignores_unrelated_settings() {
        let mut config = Config::default();
        config.turn.enabled = true;
        config.security.enforce_app_id_allowlist = false;
        config.security.require_metrics_auth = false;
        config.security.transport.token_binding.enabled = true;
        assert!(should_warn_missing_signaling_tls(&config));
    }

    #[test]
    fn metrics_auth_rejects_whitespace_only_token() {
        let mut config = Config::default();
        config.security.require_metrics_auth = true;
        config.security.metrics_auth_token = Some(" \t\n".to_string());

        let err = validate_config_security(&config)
            .expect_err("whitespace-only metrics token is not configured credentials");
        assert!(
            err.to_string()
                .contains("Metrics authentication is enabled but no credentials are configured"),
            "error must explain the missing metrics credentials: {err}"
        );
    }

    /// A zero `max_message_size` is contradictory dead config (every frame
    /// rejected, zero transport cap derived on the upgrade) and must fail
    /// startup with a diagnostic that names THIS knob — not a downstream
    /// consequence like the signal-cap comparison.
    #[test]
    fn zero_max_message_size_is_rejected_with_a_direct_diagnostic() {
        let mut config = Config::default();
        // Quiet the unrelated metrics-credentials check so the failure below
        // can only come from the knob under test.
        config.security.require_metrics_auth = false;
        config.security.max_message_size = 0;

        let err = validate_config_security(&config)
            .expect_err("max_message_size = 0 must be rejected at startup");
        assert!(
            err.to_string()
                .contains("security.max_message_size must be greater than 0"),
            "error must name security.max_message_size directly: {err}"
        );
    }

    /// The peer-metadata cap shares the Signal cap's admission shape (#524):
    /// dead-config and roster-aggregate rejections must fire at startup with
    /// diagnostics that name the contradictory pairing.
    #[test]
    fn connection_info_cap_rejects_dead_and_roster_busting_configurations() {
        // Dead config: a cap the inbound frame limit rejects first.
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.max_message_size = 4096;
        config.security.max_signal_bytes = 4096;
        config.security.max_connection_info_bytes = 4097;
        let err = validate_config_security(&config)
            .expect_err("a connection-info cap above the frame cap can never take effect");
        assert!(
            err.to_string().contains(
                "security.max_connection_info_bytes (4097) must not exceed \
                 security.max_message_size",
            ),
            "error must name the dead cap: {err}"
        );

        // Roster-aggregate config: a full roster of cap-sized entries would
        // produce a GameStarting payload past the outbound cap, closing
        // every recipient. (The dead-config rule above already binds the
        // entry cap under the frame cap, so this rule only bites when the
        // operator also lowers the outbound cap.)
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.max_outbound_message_size = 2 * 1024 * 1024;
        config.security.max_connection_info_bytes = 65_536;
        let err = validate_config_security(&config).expect_err(
            "65536-byte entries x the 128-player ceiling must exceed a 2 MiB outbound cap",
        );
        assert!(
            err.to_string()
                .contains("can produce a roster payload of 8388608 bytes"),
            "error must state the aggregate it rejects: {err}"
        );
    }

    /// Per-encoding game-data size ceilings (issue #634): dead caps (zero,
    /// above the frame cap, an empty block) fail startup validation; a
    /// well-formed block passes and keeps every unlisted encoding on the
    /// frame cap.
    #[test]
    fn game_data_byte_caps_reject_dead_configurations() {
        struct Case {
            name: &'static str,
            limits: crate::config::GameDataBytesLimits,
            expected: &'static str,
        }

        let cases = [
            Case {
                name: "zero rkyv cap",
                limits: crate::config::GameDataBytesLimits {
                    rkyv: Some(0),
                    ..Default::default()
                },
                expected: "security.max_game_data_bytes.rkyv must be greater than 0",
            },
            Case {
                name: "zero protobuf cap",
                limits: crate::config::GameDataBytesLimits {
                    protobuf: Some(0),
                    ..Default::default()
                },
                expected: "security.max_game_data_bytes.protobuf must be greater than 0",
            },
            Case {
                name: "cap above the frame cap can never take effect",
                limits: crate::config::GameDataBytesLimits {
                    rkyv: Some(4097),
                    ..Default::default()
                },
                expected: "security.max_game_data_bytes.rkyv (4097) must not exceed \
                           security.max_message_size (4096)",
            },
            Case {
                name: "block without any configured cap",
                limits: crate::config::GameDataBytesLimits::default(),
                expected: "security.max_game_data_bytes configures no encoding cap",
            },
        ];

        for case in cases {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.security.max_message_size = 4096;
            config.security.max_signal_bytes = 4096;
            config.security.max_connection_info_bytes = 4096;
            config.security.max_game_data_bytes = Some(case.limits);

            let error = match validate_config_security(&config) {
                Ok(()) => panic!("{} must fail startup validation", case.name),
                Err(error) => error,
            };
            assert!(
                error.to_string().contains(case.expected),
                "{}: expected `{}`, got `{error}`",
                case.name,
                case.expected
            );
        }

        // The healthy shape: caps under the frame cap validate cleanly.
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.max_message_size = 4096;
        config.security.max_signal_bytes = 4096;
        config.security.max_connection_info_bytes = 4096;
        config.security.max_game_data_bytes = Some(crate::config::GameDataBytesLimits {
            json: Some(4096),
            rkyv: Some(16),
            protobuf: Some(16),
            ..Default::default()
        });
        validate_config_security(&config)
            .expect("caps at or under the frame cap are valid configuration");
    }

    /// The relay byte budget shares the other rate budgets' admission shape
    /// (#519): zero is rejected on the production config path.
    #[test]
    fn zero_relay_byte_budget_is_rejected_on_the_config_path() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.rate_limit.max_relay_bytes = 0;

        let err = validate_config_security(&config)
            .expect_err("a zero relay budget rejects every game-data frame");
        assert!(
            err.to_string()
                .contains("rate_limit.max_relay_bytes must be greater than 0"),
            "error must name the zero relay budget: {err}"
        );
    }

    /// The per-room aggregate ceiling shares the sender budget's admission
    /// shape (#530): zero is rejected on the production config path.
    #[test]
    fn zero_room_relay_byte_ceiling_is_rejected_on_the_config_path() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.rate_limit.max_room_relay_bytes = 0;

        let err = validate_config_security(&config)
            .expect_err("a zero room ceiling rejects every game-data frame in every room");
        assert!(
            err.to_string()
                .contains("rate_limit.max_room_relay_bytes must be greater than 0"),
            "error must name the zero room ceiling: {err}"
        );
    }

    /// A per-app relay budget override shares the global budget's admission
    /// shape (#530): zero is rejected on the production config path.
    #[test]
    fn zero_per_app_relay_budget_override_is_rejected_on_the_config_path() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.allowed_apps = vec![AppRegistrationEntry {
            app_id: "trial-tier".to_string(),
            app_name: "Trial Tier".to_string(),
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: None,
            max_relay_bytes: Some(0),
            require_connect_token: None,
        }];

        let err = validate_config_security(&config)
            .expect_err("a zero per-app relay override rejects every game-data frame for the app");
        assert!(
            err.to_string()
                .contains("security.allowed_apps[0].max_relay_bytes must be greater than 0"),
            "error must name the zero per-app override with its index: {err}"
        );
    }

    #[test]
    fn allowed_apps_reject_blank_required_fields_with_indexed_errors() {
        let cases: [(&str, fn(&mut AppRegistrationEntry)); 2] = [
            ("app_id", |app| app.app_id = " ".to_string()),
            ("app_name", |app| app.app_name = "\n".to_string()),
        ];

        for (field, mutate) in cases {
            let mut app = AppRegistrationEntry {
                app_id: "game".to_string(),
                app_name: "Game".to_string(),
                max_rooms: None,
                max_players_per_room: None,
                rate_limit_per_minute: None,
                max_relay_bytes: None,
                require_connect_token: None,
            };
            mutate(&mut app);

            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.security.allowed_apps = vec![
                AppRegistrationEntry {
                    app_id: "valid".to_string(),
                    app_name: "Valid".to_string(),
                    max_rooms: None,
                    max_players_per_room: None,
                    rate_limit_per_minute: None,
                    max_relay_bytes: None,
                    require_connect_token: None,
                },
                app,
            ];

            let err = validate_config_security(&config)
                .expect_err("blank allowed app fields are rejected");
            let expected = format!("security.allowed_apps[1].{field}");
            assert!(
                err.to_string().contains(&expected),
                "error must point at the blank field {expected}: {err}"
            );
        }
    }

    #[test]
    fn allowed_apps_reject_duplicate_public_ids_before_policy_construction() {
        let entry = AppRegistrationEntry {
            app_id: "duplicate".to_string(),
            app_name: "First".to_string(),
            max_rooms: Some(1),
            max_players_per_room: Some(2),
            rate_limit_per_minute: Some(3),
            max_relay_bytes: None,
            require_connect_token: None,
        };
        let mut conflicting = entry.clone();
        conflicting.app_name = "Conflicting".to_string();
        conflicting.max_rooms = Some(99);

        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.allowed_apps = vec![entry, conflicting];

        let error = validate_config_security(&config)
            .expect_err("duplicate public app IDs must not use last-entry-wins semantics");
        assert!(error.to_string().contains("allowed_apps[1].app_id"));
        assert!(error.to_string().contains("duplicates an earlier entry"));
    }

    /// Allowlist IDs are echoed into logs and metrics labels; a control
    /// character or oversized byte string would poison that surface, so the
    /// shared validator refuses such an entry before policy construction.
    #[test]
    fn allowed_apps_reject_log_unsafe_ids_with_indexed_errors() {
        let cases: [(&str, fn(&mut AppRegistrationEntry)); 2] = [
            ("contains control characters", |app| {
                app.app_id = "game\n".to_string();
            }),
            ("exceeds", |app| {
                app.app_id = "a".repeat(crate::auth::MAX_APP_ID_LENGTH + 1);
            }),
        ];

        for (expected, mutate) in cases {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.security.allowed_apps = vec![AppRegistrationEntry {
                app_id: "game".to_string(),
                app_name: "Game".to_string(),
                max_rooms: None,
                max_players_per_room: None,
                rate_limit_per_minute: None,
                max_relay_bytes: None,
                require_connect_token: None,
            }];
            let mut unsafe_app = AppRegistrationEntry {
                app_id: "probe".to_string(),
                app_name: "Probe".to_string(),
                max_rooms: None,
                max_players_per_room: None,
                rate_limit_per_minute: None,
                max_relay_bytes: None,
                require_connect_token: None,
            };
            mutate(&mut unsafe_app);
            config.security.allowed_apps.push(unsafe_app);

            let err = validate_config_security(&config)
                .expect_err("log-unsafe allowlist IDs are rejected at startup");
            let message = err.to_string();
            assert!(
                message.contains("security.allowed_apps[1].app_id") && message.contains(expected),
                "error must name the log-unsafe ID at index 1 ({expected}): {err}"
            );
        }
    }

    #[test]
    fn room_code_frame_limits_keep_exact_envelope_boundaries() {
        let empty_join = serde_json::json!({"type":"JoinRoom","data":{
            "game_name":"g","room_code":"","player_name":"p"
        }});
        let parsed: crate::protocol::ClientMessage =
            serde_json::from_value(empty_join.clone()).unwrap();
        assert!(matches!(
            parsed,
            crate::protocol::ClientMessage::JoinRoom { .. }
        ));
        assert_eq!(empty_join.to_string().len(), MIN_JOIN_ROOM_ENVELOPE_BYTES);
        let relay_types = RelayTypeConfig::default();
        let defaults = super::super::ProtocolConfig::default();
        let outbound_envelope = serde_json::to_vec(&reserved_room_joined_envelope(
            3,
            &relay_types.default_relay_type,
            true,
            defaults.max_players_limit,
            defaults.enable_compact_game_data,
            defaults.enable_game_data_codecs,
        ))
        .unwrap()
        .len();
        for (name, inbound, outbound, length, accepted) in [
            (
                "inbound exact",
                100,
                1000,
                100 - MIN_JOIN_ROOM_ENVELOPE_BYTES,
                true,
            ),
            (
                "inbound one over",
                100,
                1000,
                101 - MIN_JOIN_ROOM_ENVELOPE_BYTES,
                false,
            ),
            ("outbound exact", 1000, outbound_envelope + 10, 10, true),
            ("outbound one over", 1000, outbound_envelope + 10, 11, false),
            ("inbound smaller than envelope", 1, 1000, 1, false),
            ("outbound smaller than envelope", 1000, 1, 1, false),
            (
                "impossible allocation",
                usize::MAX,
                usize::MAX,
                usize::MAX,
                false,
            ),
        ] {
            let protocol = super::super::ProtocolConfig {
                room_code_length: length,
                ..Default::default()
            };
            let result =
                validate_room_code_frame_limits(&protocol, inbound, outbound, &relay_types, true);
            assert_eq!(result.is_ok(), accepted, "{name}: {result:?}");
        }
    }

    #[test]
    fn room_code_frame_limits_reserve_authority_disabled_and_capacity_widths() {
        let relay = RelayTypeConfig::default();
        /*
           Compact game data and codecs are on by default (#2049, #2051), so
           each v3 envelope also reserves the widest sender index and codec
           profile (59 bytes).
        */
        for (capacity, envelope) in [
            (1, 624),
            (9, 624),
            (10, 625),
            (99, 625),
            (100, 626),
            (255, 626),
        ] {
            let protocol = super::super::ProtocolConfig {
                min_protocol_version: 3,
                max_players_limit: capacity,
                room_code_length: 10,
                ..Default::default()
            };
            assert!(
                validate_room_code_frame_limits(&protocol, 1000, envelope + 9, &relay, true)
                    .is_err(),
                "authority-disabled capacity {capacity} cannot fit below its envelope"
            );
            assert!(
                validate_room_code_frame_limits(&protocol, 1000, envelope + 10, &relay, true)
                    .is_ok(),
                "authority-disabled capacity {capacity} fits at its envelope"
            );
        }
    }

    #[test]
    fn room_code_frame_limits_cover_each_version_and_reconnection_policy() {
        let relay = RelayTypeConfig::default();
        /*
           Compact game data and codecs are on by default (#2049, #2051): each
           v3 envelope also reserves the widest sender index and codec
           profile. V2 never carries them.
        */
        for (version, reconnect, envelope) in [
            (2, false, 486),
            (2, true, 486),
            (3, false, 566),
            (3, true, 626),
        ] {
            let protocol = super::super::ProtocolConfig {
                min_protocol_version: version,
                max_protocol_version: version,
                room_code_length: 10,
                ..Default::default()
            };
            let message = serde_json::to_value(reserved_room_joined_envelope(
                version,
                &relay.default_relay_type,
                reconnect,
                protocol.max_players_limit,
                protocol.enable_compact_game_data,
                protocol.enable_game_data_codecs,
            ))
            .unwrap();
            let data = &message["data"];
            let player = &data["current_players"][0];
            assert_eq!(player.get("connected_at").is_some(), version == 2);
            assert_eq!(player.get("sender_index").is_some(), version == 3);
            assert_eq!(player.get("game_data_codecs").is_some(), version == 3);
            assert_eq!(player.get("game_data_format").is_some(), version == 3);
            assert_eq!(player.get("epoch").is_some(), version == 3);
            assert_eq!(player.get("seq").is_some(), version == 3);
            assert_eq!(
                data.get("reconnection_token").is_some(),
                version == 3 && reconnect
            );
            assert_eq!(data["relay_type"], "matchbox");
            assert_eq!(data["supports_authority"], false);
            assert_eq!(data["is_authority"], false);
            assert_eq!(player["is_authority"], false);
            assert_eq!(data["max_players"], 128);
            assert_eq!(data["lobby_state"], "finalized");
            assert_eq!(
                message.to_string().len(),
                envelope,
                "v{version}, reconnect={reconnect}"
            );
            assert!(validate_room_code_frame_limits(
                &protocol,
                1000,
                envelope + 10,
                &relay,
                reconnect
            )
            .is_ok());
            assert!(validate_room_code_frame_limits(
                &protocol,
                1000,
                envelope + 9,
                &relay,
                reconnect
            )
            .is_err());
        }

        /*
           Mixed deployments must reserve both wire shapes. Without a v3
           token or compact frames, the v2 timestamp makes its mandatory
           envelope larger. With compact frames and codecs on (the default),
           the v3 sender index and codec profile make the v3 envelope larger.
           Compact off turns the codec switch off too, as the loader does.
        */
        let protocol = super::super::ProtocolConfig {
            room_code_length: 10,
            enable_compact_game_data: false,
            enable_game_data_codecs: false,
            ..Default::default()
        };
        assert!(validate_room_code_frame_limits(&protocol, 1000, 491, &relay, false).is_err());
        assert!(validate_room_code_frame_limits(&protocol, 1000, 496, &relay, false).is_ok());
        let protocol = super::super::ProtocolConfig {
            room_code_length: 10,
            ..Default::default()
        };
        assert!(validate_room_code_frame_limits(&protocol, 1000, 575, &relay, false).is_err());
        assert!(validate_room_code_frame_limits(&protocol, 1000, 576, &relay, false).is_ok());
    }

    #[test]
    fn compact_room_joined_reservation_counts_the_widest_sender_index() {
        /*
           A compact v3 recipient's roster carries `sender_index` (#2049).
           The reservation must count its widest value when the switch is on,
           and keep the old size when it is off.
        */
        let relay = RelayTypeConfig::default();
        // Codecs off: this test measures the compact switch alone.
        let base = super::super::ProtocolConfig {
            room_code_length: 6,
            min_protocol_version: 3,
            enable_game_data_codecs: false,
            ..Default::default()
        };
        let envelope = serde_json::to_vec(&reserved_room_joined_envelope(
            3,
            &relay.default_relay_type,
            true,
            base.max_players_limit,
            false,
            false,
        ))
        .unwrap()
        .len();
        let index_width = r#","sender_index":4294967295"#.len();
        for (compact, cap, accepted) in [
            (false, envelope + 6, true),
            (false, envelope + 5, false),
            (true, envelope + 6, false),
            (true, envelope + index_width + 5, false),
            (true, envelope + index_width + 6, true),
        ] {
            let protocol = super::super::ProtocolConfig {
                enable_compact_game_data: compact,
                ..base.clone()
            };
            assert_eq!(
                validate_room_code_frame_limits(&protocol, 1000, cap, &relay, true).is_ok(),
                accepted,
                "compact={compact} cap={cap}"
            );
        }
    }

    #[test]
    fn room_code_frame_limits_measure_configured_labels_as_escaped_json() {
        let protocol = super::super::ProtocolConfig {
            room_code_length: 10,
            min_protocol_version: 3,
            ..Default::default()
        };
        /*
           This 8-byte label expands to 12 JSON bytes: quotes and backslashes
           each need escaping. It is legal under the relay-label policy.
        */
        let escaped_label = "a\"b\\c\"d\\";
        assert_eq!(escaped_label.len(), 8);
        let mut relay = RelayTypeConfig::default();
        relay
            .game_relay_mappings
            .insert("g".to_string(), escaped_label.to_string());
        validate_relay_labels(&relay).unwrap();
        // The default compact and codec switches (#2049, #2051) add the
        // 26-byte sender index and the 59-byte codec profile.
        assert!(validate_room_code_frame_limits(&protocol, 1000, 636, &relay, true).is_err());
        assert!(validate_room_code_frame_limits(&protocol, 1000, 640, &relay, true).is_ok());
        relay.default_relay_type = escaped_label.to_string();
        relay.game_relay_mappings.clear();
        assert!(validate_room_code_frame_limits(&protocol, 1000, 639, &relay, true).is_err());
        assert!(validate_room_code_frame_limits(&protocol, 1000, 640, &relay, true).is_ok());
    }

    #[test]
    fn loaded_config_rejects_generated_code_that_exceeds_outbound_envelope() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.max_message_size = 500;
        config.security.max_outbound_message_size = 756;
        config.security.max_signal_bytes = 1;
        config.security.max_connection_info_bytes = 1;
        config.protocol.max_players_limit = 2;
        config.server.default_max_players = 2;
        config.protocol.room_code_length = 338;
        let error = validate_config_security(&config).expect_err("reply envelope cannot fit");
        assert!(
            error.to_string().contains("protocol.room_code_length"),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("security.max_outbound_message_size"),
            "{error}"
        );
    }

    #[test]
    fn room_code_generation_config_rejects_unjoinable_codes() {
        struct Case {
            name: &'static str,
            length: usize,
            prefix: Option<&'static str>,
            expected: &'static str,
        }

        let cases = [
            Case {
                name: "code exceeds inbound frame",
                length: 65_537,
                prefix: None,
                expected: "protocol.room_code_length",
            },
            Case {
                name: "no space for inbound envelope",
                length: 65_536,
                prefix: Some("EU"),
                expected: "protocol.room_code_length",
            },
            Case {
                name: "impossible allocation",
                length: usize::MAX,
                prefix: None,
                expected: "protocol.room_code_length",
            },
            Case {
                name: "zero total length",
                length: 0,
                prefix: None,
                expected: "protocol.room_code_length must be greater than 0",
            },
            Case {
                name: "blank configured prefix",
                length: 6,
                prefix: Some(" \t"),
                expected: "server.room_code_prefix must not be blank",
            },
            Case {
                name: "punctuation in prefix",
                length: 6,
                prefix: Some("EU-"),
                expected: "server.room_code_prefix must contain only ASCII alphanumeric",
            },
            Case {
                name: "non-ASCII prefix",
                length: 6,
                prefix: Some("ÉU"),
                expected: "server.room_code_prefix must contain only ASCII alphanumeric",
            },
            Case {
                name: "prefix consumes entire code",
                length: 6,
                prefix: Some("ABCDEF"),
                expected: "server.room_code_prefix must be shorter than protocol.room_code_length",
            },
            Case {
                name: "prefix exceeds code",
                length: 6,
                prefix: Some("ABCDEFG"),
                expected: "server.room_code_prefix must be shorter than protocol.room_code_length",
            },
        ];

        for case in cases {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.protocol.room_code_length = case.length;
            config.server.room_code_prefix = case.prefix.map(ToString::to_string);

            let error = match validate_config_security(&config) {
                Ok(()) => panic!("{} must fail startup validation", case.name),
                Err(error) => error,
            };
            assert!(
                error.to_string().contains(case.expected),
                "{}: expected `{}`, got `{error}`",
                case.name,
                case.expected
            );
        }
    }

    /// Startup requires a positive room-maintenance cadence.
    #[test]
    fn zero_room_cleanup_interval_is_rejected() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.server.room_cleanup_interval = 0;

        let err = validate_config_security(&config)
            .expect_err("zero room_cleanup_interval must be rejected");
        assert!(
            err.to_string().contains("server.room_cleanup_interval"),
            "error must name the offending field: {err}"
        );
    }

    /// Startup requires a positive rate-limit accounting window.
    #[test]
    fn zero_rate_limit_time_window_is_rejected() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.rate_limit.time_window = 0;

        let err = validate_config_security(&config)
            .expect_err("zero rate_limit.time_window must be rejected");
        assert!(
            err.to_string().contains("rate_limit.time_window"),
            "error must name the offending field: {err}"
        );
    }

    /// A zero `server.reconnection_window` is rejected (#431): every token is
    /// issued already expired and every reconnect-eligibility deadline is
    /// already past, so reconnection is silently dead while
    /// `enable_reconnection` reads true. Deliberate disable has a dedicated
    /// switch (`server.enable_reconnection=false`), so zero has no meaning.
    #[test]
    fn zero_reconnection_window_is_rejected() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.server.reconnection_window = 0;

        let err = validate_config_security(&config)
            .expect_err("zero reconnection_window must be rejected");
        let err = err.to_string();
        assert!(
            err.contains("server.reconnection_window"),
            "error must name the offending field: {err}"
        );
        assert!(
            err.contains("enable_reconnection"),
            "error must point at the dedicated off switch: {err}"
        );
    }

    /// Zero-valued total-rejection caps fail startup with a diagnostic that
    /// names the offending knob and states the consequence (#430). Each cap
    /// below shares one failure shape: a configured `0` silently rejects
    /// EVERY registration, room creation, join, or signal while reading like
    /// the conventional "unlimited" value, and the only symptom is
    /// per-connection rejection logs. They must be rejected as loudly as the
    /// sibling size caps above.
    #[test]
    fn zero_total_rejection_caps_are_rejected_with_direct_diagnostics() {
        fn app_entry(mutate: impl FnOnce(&mut AppRegistrationEntry)) -> AppRegistrationEntry {
            let mut app = AppRegistrationEntry {
                app_id: "game".to_string(),
                app_name: "Game".to_string(),
                max_rooms: None,
                max_players_per_room: None,
                rate_limit_per_minute: None,
                max_relay_bytes: None,
                require_connect_token: None,
            };
            mutate(&mut app);
            app
        }

        let cases: &[(&str, &str, fn(&mut Config))] = &[
            (
                "security.max_connections_per_ip",
                "IpLimitExceeded",
                |config| config.security.max_connections_per_ip = 0,
            ),
            ("security.max_connections", "CapacityExceeded", |config| {
                config.security.max_connections = 0
            }),
            (
                "rate_limit.max_room_creations",
                "per-game room cap",
                |config| config.rate_limit.max_room_creations = 0,
            ),
            ("rate_limit.max_join_attempts", "spectator-join", |config| {
                config.rate_limit.max_join_attempts = 0
            }),
            (
                "rate_limit.max_signals",
                "connection candidates",
                |config| config.rate_limit.max_signals = 0,
            ),
            (
                "rate_limit.max_inbound_error_replies",
                "closes every connection on its first rejected frame",
                |config| config.rate_limit.max_inbound_error_replies = 0,
            ),
            (
                "server.max_rooms_per_game",
                "rejects every room creation",
                |config| config.server.max_rooms_per_game = 0,
            ),
            (
                "server.max_rooms",
                "zero server-wide cap rejects every room creation",
                |config| config.server.max_rooms = 0,
            ),
            (
                "protocol.max_game_name_length",
                "no room can ever be created",
                |config| config.protocol.max_game_name_length = 0,
            ),
            (
                "protocol.max_player_name_length",
                "no client can ever join",
                |config| config.protocol.max_player_name_length = 0,
            ),
            (
                "protocol.max_players_limit",
                "requested room capacity",
                |config| config.protocol.max_players_limit = 0,
            ),
            (
                "security.allowed_apps[0].max_rooms",
                "room creation for this app",
                |config| {
                    config.security.allowed_apps = vec![app_entry(|app| app.max_rooms = Some(0))]
                },
            ),
            (
                "security.allowed_apps[0].max_players_per_room",
                "every join for this app",
                |config| {
                    config.security.allowed_apps =
                        vec![app_entry(|app| app.max_players_per_room = Some(0))]
                },
            ),
            (
                "security.allowed_apps[0].rate_limit_per_minute",
                "every Authenticate for this app",
                |config| {
                    config.security.allowed_apps =
                        vec![app_entry(|app| app.rate_limit_per_minute = Some(0))]
                },
            ),
        ];

        for (field, consequence, set_zero) in cases {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            set_zero(&mut config);

            let err = validate_config_security(&config)
                .expect_err("a zero cap that rejects all traffic must fail startup");
            let err = err.to_string();
            assert!(
                err.contains(field),
                "error must name {field} directly: {err}"
            );
            assert!(
                err.contains(consequence),
                "error for {field} must state its consequence ({consequence}): {err}"
            );
        }
    }

    /// #2057: codec frames are compact frames, so the codec switch without
    /// the compact switch fails startup, and with it passes.
    #[test]
    fn game_data_codecs_need_compact_game_data() {
        for (compact, codecs, valid) in [
            (false, false, true),
            (true, false, true),
            (true, true, true),
            (false, true, false),
        ] {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.protocol.enable_compact_game_data = compact;
            config.protocol.enable_game_data_codecs = codecs;
            match validate_config_security(&config) {
                Ok(()) => assert!(valid, "compact={compact} codecs={codecs} must fail"),
                Err(error) => {
                    assert!(!valid, "compact={compact} codecs={codecs}: {error}");
                    assert!(
                        error.to_string().contains(
                            "protocol.enable_game_data_codecs needs protocol.enable_compact_game_data"
                        ),
                        "{error}"
                    );
                }
            }
        }
    }

    /// A zero `websocket.batch_interval_ms` is rejected ONLY when batching is
    /// enabled (the value is the flush `interval` period, which panics on zero).
    #[test]
    fn zero_batch_interval_is_rejected_when_batching_enabled() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.websocket.enable_batching = true;
        config.websocket.batch_interval_ms = 0;

        let err = validate_config_security(&config)
            .expect_err("zero batch_interval_ms with batching on must be rejected");
        assert!(
            err.to_string().contains("websocket.batch_interval_ms"),
            "error must name the offending field: {err}"
        );
    }

    /// Timeout inversion (BUG-2): the slow-consumer grace period must be
    /// strictly less than the activity-reaper deadline. Data-driven over the
    /// boundary. `ping_timeout` default is 30 s (30000 ms). This asserts the
    /// check's NECESSARY floor — it rejects `slow >= ping` (the provable
    /// inversion region derived by `formal/tla/SenderPacingReaper.tla`)
    /// and accepts `slow < ping`. Passing the floor is not a safety
    /// certificate: a thin margin can still invert under load, which is an
    /// operator sizing concern (see `validate_config_security`).
    #[test]
    fn slow_consumer_timeout_must_be_below_ping_deadline() {
        // (slow_consumer_timeout_ms, ping_timeout_secs, expect_ok)
        let cases = [
            (5_000_u64, 30_u64, true), // default: well below
            (29_999, 30, true),        // just below the 30000 ms deadline
            (30_000, 30, false),       // equal: reaper could win → rejected
            (60_000, 30, false),       // above: the classic inversion → rejected
            (60_000, 0, true),         // ping_timeout 0 disables the reaper: no inversion
            (10_000, 5, false),        // 10000 ms >= 5000 ms deadline → rejected
        ];

        for (slow_ms, ping_s, expect_ok) in cases {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.websocket.slow_consumer_timeout_ms = slow_ms;
            config.server.ping_timeout = ping_s;

            let result = validate_config_security(&config);
            assert_eq!(
                result.is_ok(),
                expect_ok,
                "slow_consumer_timeout_ms={slow_ms}, ping_timeout={ping_s}s"
            );
            if !expect_ok {
                let err = result.unwrap_err().to_string();
                assert!(
                    err.contains("slow_consumer_timeout_ms") && err.contains("ping_timeout"),
                    "rejection must name both offending fields: {err}"
                );
            }
        }
    }

    /// The heartbeat throttle must stay below the inactive-room deadline, or the
    /// throttled room-activity refresh can let GC reap an occupied room (BUG-1
    /// via misconfiguration). Data-driven over the boundary.
    #[test]
    fn heartbeat_throttle_must_be_below_inactive_room_timeout() {
        // (heartbeat_throttle_secs, inactive_room_timeout_secs, expect_ok)
        let cases = [
            (30_u64, 3600_u64, true), // defaults: well below
            (3599, 3600, true),       // just below
            (3600, 3600, false),      // equal: refresh can lag the reaper → rejected
            (7200, 3600, false),      // above: the misconfig bugbot flagged → rejected
            (0, 3600, true),          // 0 disables throttling (refresh every heartbeat) → safe
        ];

        for (throttle, inactive, expect_ok) in cases {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.server.heartbeat_throttle_secs = throttle;
            config.server.inactive_room_timeout = inactive;

            let result = validate_config_security(&config);
            assert_eq!(
                result.is_ok(),
                expect_ok,
                "heartbeat_throttle_secs={throttle}, inactive_room_timeout={inactive}"
            );
            if !expect_ok {
                let err = result.unwrap_err().to_string();
                assert!(
                    err.contains("heartbeat_throttle_secs")
                        && err.contains("inactive_room_timeout"),
                    "rejection must name both offending fields: {err}"
                );
            }
        }
    }

    /// With batching DISABLED the flush interval is never constructed, so a zero
    /// `batch_interval_ms` is harmless and must not block startup.
    #[test]
    fn zero_batch_interval_is_allowed_when_batching_disabled() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.websocket.enable_batching = false;
        config.websocket.batch_interval_ms = 0;

        assert!(
            validate_config_security(&config).is_ok(),
            "zero batch_interval_ms is harmless when batching is disabled"
        );
    }

    /// The coalescing-window ceiling holds through the full config admission
    /// path, not only the `WebSocketConfig` unit seam: an oversized
    /// `batch_interval_ms` would overflow the `Latest` front's
    /// `front_enqueued_at + batch_interval` deadline in the batched receiver
    /// (park-until-queue-progress), so it must be rejected at startup while
    /// batching is enabled and stay inert when disabled.
    #[test]
    fn oversized_batch_interval_follows_batching_gate_through_config_admission() {
        // (enable_batching, batch_interval_ms, max_sojourn_ms, expect_ok)
        let cases = [
            (true, 60_000_u64, 120_000_u64, true), // at the ceiling
            (true, 60_001, 120_002, false),        // one past the ceiling
            (true, u64::MAX, u64::MAX, false),     // absurd value → deadline overflow region
            (false, u64::MAX, u64::MAX, true),     // value unread when batching is disabled
        ];

        for (enable_batching, batch_interval_ms, max_sojourn_ms, expect_ok) in cases {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.websocket.enable_batching = enable_batching;
            config.websocket.batch_interval_ms = batch_interval_ms;
            config.websocket.max_sojourn_ms = max_sojourn_ms;

            let result = validate_config_security(&config);
            assert_eq!(
                result.is_ok(),
                expect_ok,
                "enable_batching={enable_batching}, batch_interval_ms={batch_interval_ms}"
            );
            if !expect_ok {
                let err = result.unwrap_err().to_string();
                assert!(
                    err.contains("batch_interval_ms must not exceed"),
                    "rejection must name the ceiling: {err}"
                );
            }
        }
    }

    /// The inbound and outbound message caps must keep the relay envelope
    /// headroom (#396 sweep). `max_message_size` above `max_outbound_message_size`
    /// is a total-rejection configuration of exactly the class that previously
    /// shipped silently (see the zero-cap cases): every relayed game-data frame
    /// would be admitted at ingress and then fail-closed at the recipient with
    /// `1009 outbound_message_too_large`. Equality is part of the same failure
    /// class, not an exception: the relayed frame grows by the relay envelope
    /// (sender id, delivery stamps), so an admitted near-max frame overflows the
    /// matching outbound cap. Data-driven over the boundary.
    #[test]
    fn max_message_size_must_not_exceed_max_outbound_message_size() {
        let (inbound_default, outbound_default) = {
            let config = Config::default();
            (
                config.security.max_message_size,
                config.security.max_outbound_message_size,
            )
        };
        assert!(
            outbound_default - inbound_default
                > crate::config::defaults::RELAY_ENVELOPE_HEADROOM_BYTES,
            "defaults must stay a sane pairing"
        );

        let headroom = crate::config::defaults::RELAY_ENVELOPE_HEADROOM_BYTES;
        let inbound = 1_048_576;

        // (inbound, outbound, expect_ok)
        let cases = [
            (inbound_default, outbound_default, true),
            // The old "equality stays legal" pin was wrong: the relayed frame
            // is strictly larger than the admitted frame, so a matching
            // outbound cap closes the recipient with `1009`.
            (inbound, inbound, false),
            // One byte below the required headroom still overflows.
            (inbound, inbound + headroom - 1, false),
            // Exactly the headroom covers the fixed relay envelope.
            (inbound, inbound + headroom, true),
            // Genuine inversion: ingress admits what egress cannot re-emit.
            (2_097_152, 1_048_576, false),
        ];

        for (inbound, outbound, expect_ok) in cases {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.security.max_message_size = inbound;
            config.security.max_outbound_message_size = outbound;

            let result = validate_config_security(&config);
            assert_eq!(
                result.is_ok(),
                expect_ok,
                "max_message_size={inbound}, max_outbound_message_size={outbound}"
            );
            if !expect_ok {
                let err = result.unwrap_err().to_string();
                assert!(
                    err.contains("security.max_message_size")
                        && err.contains("security.max_outbound_message_size"),
                    "rejection must name both offending fields: {err}"
                );
                assert!(
                    err.contains("1009 outbound_message_too_large"),
                    "rejection must state its consequence: {err}"
                );
            }
        }
    }

    /// The default room capacity must be admissible through the same ceiling
    /// that admission enforces per request: rooms created without an explicit
    /// `max_players` use `server.default_max_players`
    /// (`room_service` `max_players.unwrap_or(default)`), and
    /// `validate_max_players_with_config` rejects anything above
    /// `protocol.max_players_limit` — or a zero default — with
    /// `InvalidMaxPlayers`. A mispairing or zero passes startup and then
    /// rejects every default-capacity room at request time — the deferred
    /// total-rejection shape this validator exists to prevent. Data-driven
    /// over the boundary.
    #[test]
    fn default_max_players_must_be_admissible_under_the_protocol_limit() {
        // (default_max_players, max_players_limit, expect_ok)
        let cases = [
            (8_u8, 100_u8, true), // defaults
            (100, 100, true),     // exactly at the ceiling: still admissible
            (101, 100, false),    // one past: every default-capacity room rejected
            (200, 100, false),    // classic mispairing
            (8, 8, true),         // tight but consistent pairing
            (0, 100, false),      // zero default: every default-capacity room rejected
        ];

        for (default_max_players, max_players_limit, expect_ok) in cases {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.server.default_max_players = default_max_players;
            config.protocol.max_players_limit = max_players_limit;

            let result = validate_config_security(&config);
            assert_eq!(
                result.is_ok(),
                expect_ok,
                "default_max_players={default_max_players}, \
                 max_players_limit={max_players_limit}"
            );
            if !expect_ok {
                let err = result.unwrap_err().to_string();
                assert!(
                    err.contains("server.default_max_players"),
                    "rejection must name the offending field: {err}"
                );
                assert!(
                    err.contains("InvalidMaxPlayers"),
                    "rejection must state its consequence: {err}"
                );
                if default_max_players > 0 {
                    // Pairing rejections must name both knobs; the zero-floor
                    // rejection names only the zeroed default.
                    assert!(
                        err.contains("protocol.max_players_limit"),
                        "pairing rejection must name both offending fields: {err}"
                    );
                }
            }
        }
    }

    /// A zero `server.inactive_room_timeout` is rejected: an occupied room is
    /// reaped whenever `idle_for > inactive_room_timeout`, so a zero deadline
    /// deletes live rooms in every quiet gap between activity refreshes. The
    /// BUG-1 inversion check alone cannot catch this: its
    /// `heartbeat_throttle_secs == 0` arm (throttle disabled — every heartbeat
    /// refreshes) is exempt precisely because refreshes are immediate, yet with
    /// a zero deadline even immediate refreshes leave a reapable gap. The
    /// direct check keeps the diagnostic precise and independent of the
    /// throttle pairing. Data-driven across both throttle arms.
    #[test]
    fn zero_inactive_room_timeout_is_rejected_including_the_throttle_disabled_arm() {
        // (heartbeat_throttle_secs, inactive_room_timeout_secs, expect_ok)
        let cases = [
            (30_u64, 3600_u64, true), // defaults
            (0, 3600, true),          // throttle disabled, healthy deadline
            (3600, 3600, false),      // BUG-1 inversion (throttle >= deadline)
            (30, 0, false),           // zero deadline, throttled refreshes
            (0, 0, false),            // the previously-exempt bypass arm
        ];

        for (throttle, inactive, expect_ok) in cases {
            let mut config = Config::default();
            config.security.require_metrics_auth = false;
            config.server.heartbeat_throttle_secs = throttle;
            config.server.inactive_room_timeout = inactive;

            let result = validate_config_security(&config);
            assert_eq!(
                result.is_ok(),
                expect_ok,
                "heartbeat_throttle_secs={throttle}, inactive_room_timeout={inactive}"
            );
            if !expect_ok {
                let err = result.unwrap_err().to_string();
                assert!(
                    err.contains("server.inactive_room_timeout"),
                    "rejection must name the inactive-room deadline: {err}"
                );
            }
        }
    }

    #[test]
    fn extreme_event_buffer_size_is_rejected_before_server_startup() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.server.event_buffer_size = usize::MAX;

        let error = validate_config_security(&config)
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(error.contains("server.event_buffer_size must not exceed"));
    }
    /// The optional tenant connect-token block (issue #517) must carry a
    /// parseable verification key: a present-but-garbage key is a startup
    /// error, never a silently keyless server.
    #[test]
    fn connect_token_requires_a_parseable_verification_key() {
        use base64::Engine as _;
        // A genuinely-curve-valid key through the dependency itself so the
        // positive case cannot rot against `VerifyingKey` strictness.
        use ed25519_dalek::SigningKey;
        let signing = SigningKey::from_bytes(&[7_u8; 32]);
        let valid = base64::engine::general_purpose::STANDARD.encode(signing.verifying_key());

        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.connect_token = Some(crate::config::ConnectTokenConfig {
            public_key: valid,
            public_key_path: None,
            required: false,
        });
        assert!(
            validate_config_security(&config).is_ok(),
            "a valid key validates"
        );

        let mut identity = [0_u8; 32];
        identity[0] = 1;
        for bad in [
            base64::engine::general_purpose::STANDARD.encode(identity),
            String::new(),
            base64::engine::general_purpose::STANDARD.encode([9_u8; 31]),
            "not-a-key".to_string(),
        ] {
            config.security.connect_token = Some(crate::config::ConnectTokenConfig {
                public_key: bad.clone(),
                public_key_path: None,
                required: false,
            });
            let error = validate_config_security(&config)
                .expect_err("an invalid or weak key must fail validation");
            assert!(
                error.to_string().contains("security.connect_token"),
                "error must name the config seam: {error}"
            );
        }
    }

    /// Per-app tenant-credential enforcement (issue #574) with no
    /// verification key configured is dead config: every handshake for the
    /// flagged app would be refused with no remedy. The SIGHUP reload runs
    /// this same gate, so a reload that would strip the key while an entry
    /// still requires tokens is rejected wholesale and the running
    /// deployment keeps both its key and its registry.
    #[test]
    fn require_connect_token_entry_without_a_key_is_dead_config() {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.allowed_apps = vec![crate::config::AppRegistrationEntry {
            app_id: "gated".to_string(),
            app_name: "Gated".to_string(),
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: None,
            max_relay_bytes: None,
            require_connect_token: Some(true),
        }];

        let error = validate_config_security(&config)
            .expect_err("a required entry with no key must fail validation");
        assert!(
            error.to_string().contains("require_connect_token"),
            "error must name the per-app flag: {error}"
        );

        // The same registry validates once a parseable key exists...
        use base64::Engine as _;
        use ed25519_dalek::SigningKey;
        let signing = SigningKey::from_bytes(&[11_u8; 32]);
        config.security.connect_token = Some(crate::config::ConnectTokenConfig {
            public_key: base64::engine::general_purpose::STANDARD.encode(signing.verifying_key()),
            public_key_path: None,
            required: false,
        });
        assert!(
            validate_config_security(&config).is_ok(),
            "a configured key satisfies the per-app requirement"
        );

        // ...and per-app entries that do not enforce need no key at all.
        config.security.connect_token = None;
        config.security.allowed_apps[0].require_connect_token = Some(false);
        assert!(
            validate_config_security(&config).is_ok(),
            "an opt-out entry is valid without a key"
        );
        config.security.allowed_apps[0].require_connect_token = None;
        assert!(
            validate_config_security(&config).is_ok(),
            "an inheriting entry is valid without a key"
        );
    }
}
