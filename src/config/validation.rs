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
        cfg!(unix),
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
fn core_runtimes_error(enabled: bool, compiled: bool, unix: bool) -> Option<&'static str> {
    if !enabled {
        None
    } else if !compiled {
        Some(
            "server.core_runtimes=true requires a binary compiled with the `core-runtimes` \
             Cargo feature (rebuild with `--features core-runtimes`)",
        )
    } else if !unix {
        Some(
            "server.core_runtimes=true requires a Unix system: on others, the server cannot \
             move a live connection to another runtime",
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

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "validation_tests.rs"]
mod tests;
