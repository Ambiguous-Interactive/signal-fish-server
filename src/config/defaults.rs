//! Default value functions for configuration fields.
//!
//! This module contains all the default value functions used by serde's `#[serde(default = ...)]`
//! attributes throughout the configuration system. Functions are organized by category for
//! easier maintenance.

use super::logging::LogFormat;
use super::security::ClientAuthMode;
use serde::{Deserialize, Serialize};
use std::fmt;

// =============================================================================
// Port & Root Config
// =============================================================================

pub const fn default_port() -> u16 {
    3536
}

// =============================================================================
// Server Defaults
// =============================================================================

pub const fn default_max_players() -> u8 {
    8
}

pub const fn default_ping_timeout() -> u64 {
    30
}

/// Default smallest room that gets a core thread with `server.core_runtimes`
/// (#2021).
pub const fn default_core_runtimes_min_connections() -> std::num::NonZeroU16 {
    std::num::NonZeroU16::MIN.saturating_add(2)
}

/// Default threshold for heartbeat throttling (seconds).
/// Controls how frequently heartbeat timestamps are recorded.
pub const fn default_heartbeat_throttle_secs() -> u64 {
    30
}

pub const fn default_room_cleanup_interval() -> u64 {
    60
}

pub const fn default_drain_grace_secs() -> u64 {
    30
}

/// Default cap on live rooms with one game name.
///
/// 5,000: a server with one game must not stop below its measured capacity.
/// The highest measured count of active 2-player rooms is 4,065, on a
/// c7g.xlarge (#2014). Half of the server-wide ceiling, so that one game name
/// cannot take every room.
pub const fn default_max_rooms_per_game() -> usize {
    5_000
}

/// Per-connection inbound error-reply budget per 60-second window
/// (issue #518). Bounds the 1:1 amplification where one attacker frame buys
/// one polite server error reply (malformed JSON, oversized text, wrong-state
/// refusals); admitted traffic never touches this gate because every message
/// kind carries its own budget. 3,000 per window (~50 rejected frames/s
/// sustained) is unreachable for any honest client while still bounding
/// nuisance amplification.
pub const fn default_max_inbound_error_replies() -> u32 {
    3000
}

/// Server-wide live-room ceiling across every game name (issue #518). In
/// open/allowlist-disabled mode an attacker can mint arbitrarily many game
/// names, so the per-game cap alone bounds total rooms only by memory. 10,000
/// is the default connection ceiling in rooms of two: generous for honest
/// deployments, bounded for hostile ones.
pub const fn default_max_rooms() -> usize {
    10_000
}

pub const fn default_empty_room_timeout() -> u64 {
    300 // 5 minutes
}

pub const fn default_inactive_room_timeout() -> u64 {
    3600 // 1 hour
}

pub const fn default_reconnection_window() -> u64 {
    300 // 5 minutes
}

pub const fn default_event_buffer_size() -> usize {
    100 // Buffer last 100 events per room
}

pub const fn default_enable_reconnection() -> bool {
    true // Enable reconnection by default
}

// =============================================================================
// Rate Limit Defaults
// =============================================================================

pub const fn default_max_room_creations() -> u32 {
    5
}

pub const fn default_rate_limit_time_window() -> u64 {
    60
}

pub const fn default_max_join_attempts() -> u32 {
    20
}

pub const fn default_max_signals() -> u32 {
    600
}

pub const fn default_max_signal_errors() -> u32 {
    60
}

/// Default per-sender game-data relay byte budget per `rate_limit.time_window`
/// (256 MiB per 60-second window, about 4.5 MB/s sustained).
///
/// The relayed game-data fan-out previously had no sender-side budget at all
/// (issue #519): one player could stream 64 KiB frames to a full roster at
/// line rate on the operator's egress bill. The default sits comfortably
/// above demonstrated real sessions (a full roster relaying 64 KiB at 30 Hz
/// submits ~2 MB/s inbound) while bounding a flooding sender to a fixed,
/// metered share. Fixed-window accounting shares the documented 2x
/// boundary-burst trade-off of the other budgets.
pub const fn default_max_relay_bytes() -> u64 {
    256 * 1024 * 1024 // 256 MiB per window
}

/// Default per-room aggregate game-data relay byte budget per
/// `rate_limit.time_window` (1 GiB per 60-second window).
///
/// The per-sender budget bounds one sender; many small senders in one room
/// can still multiply egress (issue #530). The default admits roughly four
/// simultaneously maxed per-sender budgets — far above demonstrated real
/// sessions — while bounding the room's aggregate submit volume to a fixed,
/// metered share. Fixed-window accounting shares the documented 2x
/// boundary-burst trade-off of the other budgets.
pub const fn default_max_room_relay_bytes() -> u64 {
    4 * 256 * 1024 * 1024 // 1 GiB per window
}

// =============================================================================
// Protocol Defaults
// =============================================================================

pub const fn default_max_game_name_length() -> usize {
    64
}

pub const fn default_room_code_length() -> usize {
    6
}

pub const fn default_max_player_name_length() -> usize {
    32
}

/// Default ceiling on the players of one room: 128, the largest measured room
/// (#2014).
pub const fn default_max_players_limit() -> u8 {
    128
}

pub const fn default_enable_message_pack_game_data() -> bool {
    true
}

/// Compact game data is on by default (#2049): the #2014 measurement
/// accepted compact frames. A client that does not request
/// `compact_game_data` gets the same frames as with the switch off.
pub const fn default_enable_compact_game_data() -> bool {
    true
}

/// Game-data codecs are on by default (#2051): the #2014 experiment rule
/// accepted `zstd_stream` in #2051's windows 17 and 18. A client that does
/// not request `game_data_codecs` never gets a codec frame. The loader
/// gives an unset codec switch the compact switch's value, so a config
/// that turns compact off turns codecs off with it.
pub const fn default_enable_game_data_codecs() -> bool {
    true
}

/// SDK platform/version enforcement is OPT-IN (issue #136, F6): with the
/// old `true` default, the prepopulated platform list made a default-config
/// server reject every client that did not claim to be one of the known
/// engines — including `platform: None` (the reference clients) and any
/// custom/Rust client. Deployments that ship engine SDKs enable it
/// explicitly alongside their own version floors.
pub const fn default_sdk_enforce() -> bool {
    false
}

pub const fn default_min_protocol_version() -> u16 {
    super::protocol::SERVER_MIN_PROTOCOL_VERSION
}

pub const fn default_max_protocol_version() -> u16 {
    super::protocol::SERVER_MAX_PROTOCOL_VERSION
}

// =============================================================================
// Session Defaults
// =============================================================================

/// Default session topology: mesh-first. Rooms attempt the richest WebRTC
/// peer-to-peer rung and fall back host → relay as member capability requires
/// (issue #729: relay is the fallback, never the goal; the relay floor itself
/// never closes). Pin `session.default_topology: "relay"` for the old
/// relay-first behavior.
pub const fn default_session_topology() -> crate::protocol::Topology {
    crate::protocol::Topology::Mesh
}

/// WebRTC transport is enabled by default (it is the only true browser P2P path).
pub const fn default_enable_webrtc() -> bool {
    true
}

/// Direct (LAN / routable) transport is enabled by default.
pub const fn default_enable_direct() -> bool {
    true
}

/// ICE pre-gather on `RoomJoined` / `Reconnected` is enabled by default: it only
/// fires for v3 WebRTC-capable joiners of non-relay-desired, non-finalized rooms,
/// so the v2 wire (and any relay deployment) is untouched either way.
pub const fn default_enable_ice_pregather() -> bool {
    true
}

// =============================================================================
// Player Name Validation Defaults
// =============================================================================

pub const fn default_allow_unicode_player_names() -> bool {
    true
}

pub const fn default_allow_spaces_in_player_names() -> bool {
    true
}

pub const fn default_allow_leading_trailing_whitespace() -> bool {
    false
}

pub fn default_allowed_player_name_symbols() -> Vec<char> {
    vec!['-', '_']
}

// =============================================================================
// Server Deployment Defaults
// =============================================================================

pub fn default_region_id() -> String {
    "default".to_string()
}

// =============================================================================
// Logging Defaults
// =============================================================================

pub fn default_log_dir() -> String {
    "logs".to_string()
}

pub fn default_log_filename() -> String {
    "server.log".to_string()
}

pub fn default_rotation() -> String {
    "daily".to_string()
}

/// File logging is off by default (issue #526): stdout is the single log
/// sink, and rolling files without a size cap grow without bound — in a
/// container that writes into the writable layer between stdout shipments.
/// Operators who run their own log management opt in explicitly.
pub const fn default_enable_file_logging() -> bool {
    false
}

pub const fn default_log_format() -> LogFormat {
    LogFormat::Json
}

// =============================================================================
// Security Defaults
// =============================================================================

pub fn default_cors_origins() -> String {
    "http://localhost:3000,http://localhost:5173".to_string()
}

pub const fn default_require_auth() -> bool {
    true // Enforce the app-ID allowlist by default; opt out only for explicit development scenarios
}

pub const fn default_max_message_size() -> usize {
    65536 // 64KB
}

/// Default maximum aggregate application payload for one server-to-client
/// WebSocket message. The limit is intentionally independent of the inbound
/// cap because snapshots and replay messages aggregate multiple accepted
/// client values.
pub const fn default_max_outbound_message_size() -> usize {
    8 * 1024 * 1024 // 8 MiB
}

/// Largest configurable outbound WebSocket application payload.
///
/// Keeping the deployment value at or below 64 MiB gives JavaScript and
/// 32-bit clients one exact, portable integer range while also bounding the
/// server's fallible materialization buffer.
pub const MAX_OUTBOUND_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

/// Minimum headroom the outbound cap must keep above the inbound frame cap.
///
/// An admitted inbound frame is re-emitted to roommates with the relay
/// envelope attached, so its relayed form is strictly larger than what the
/// inbound cap admitted, by at least the fixed envelope. Bounded per carrier:
///
/// - JSON `GameData`: `"from_player":"<hyphenated-uuid>"` (~54 bytes) plus
///   v3 delivery stamps (`"seq":<u64>,"epoch":<u32>`, ~40 bytes max) and
///   envelope punctuation.
/// - Binary `GameData`: the fixed MessagePack envelope (16-byte sender id,
///   encoding, delivery stamps, framing header, ~50 bytes).
/// - Relayed `Signal`: the sender id field, ~70 bytes with envelope.
///
/// Worst fixed-envelope case is ~150 bytes; 256 keeps roughly 1.7x margin.
///
/// This headroom covers only the fixed envelope. Value-level
/// re-serialization can still grow a frame beyond it — JSON number
/// normalization (`9e9` becomes `9000000000.0`) and the MessagePack→JSON
/// fallback's escaping being the known cases — and such a frame remains
/// enforced fail-closed at write time (`1009 outbound_message_too_large`).
/// The headroom exists so that ordinary, envelope-only growth can never
/// close a recipient; deployments that relay adversarial payloads should
/// keep a proportionally larger gap.
pub const RELAY_ENVELOPE_HEADROOM_BYTES: usize = 256;

/// Default cap on the serialized size of a v3 `Signal` payload (16 KiB):
/// generously above any real SDP/ICE payload, well under the 64 KiB
/// `max_message_size` frame cap.
pub const fn default_max_signal_bytes() -> usize {
    16384 // 16KB
}

/// Default cap on the serialized size of one self-declared peer-metadata
/// entry (`ProvideConnectionInfo`, 8 KiB).
///
/// The entry is stored and broadcast verbatim to every room member (in
/// `GameStarting.peer_connections`, and in room snapshots for v2
/// recipients), so an unbounded entry
/// is a peer-eviction primitive: a full roster of oversized entries can push
/// the aggregate payload past `security.max_outbound_message_size`, closing
/// every recipient with `1009 outbound_message_too_large` (issue #524). The
/// default keeps the worst-case aggregate at default ceilings tiny:
/// 8 KiB x `protocol.max_players_limit` (128) = 1 MiB, a fraction of the
/// 8 MiB outbound cap.
pub const fn default_max_connection_info_bytes() -> usize {
    8192 // 8KB
}

/// Default cap on concurrent connections from one IP.
///
/// 64, not 24: a fully seated room roster registers every seat from its own
/// IP — players plus the auto-derived spectator capacity of 2× the player
/// ceiling — so the previous default of 24 equaled exactly one default roster
/// (8 players + 16 spectators) with zero slack, refusing the first reconnect
/// churn or extra tab behind one NAT. 64 covers the documented 16-player
/// LAN-party/office NAT use case (16 players + 32 spectators = 48) with
/// reconnect headroom. (This is the connection limiter only; the number of
/// players in a single room is bounded separately by that room's
/// `max_players`, default 8, and the server-wide ceiling is
/// [`default_max_connections`].)
pub const fn default_max_connections_per_ip() -> usize {
    64
}

/// Default server-wide concurrent-connection ceiling (20,000).
///
/// The per-IP cap bounds one source; total ownership is still multiplied by
/// the number of distinct source IPs (a botnet or a large NAT pool can
/// multiply it, issue #502 item 2). The smallest measured host sets the
/// default: a t4g.micro (1 GiB) held 28,460 near-idle connections with 495 MiB
/// of server memory (#2014 window 29). 20,000 are about 350 MiB there, which
/// leaves memory for the operating system, for reconnection records and for
/// queued messages. A c7g.xlarge (8 GiB) held 84,512, so operators of a larger
/// host should raise it deliberately with capacity evidence.
pub const fn default_max_connections() -> usize {
    20_000
}

/// The built-in TLS listener holds no TLS buffer while a connection waits
/// (#2019). `false` uses tokio-rustls's buffered stream.
pub const fn default_tls_lean_buffers() -> bool {
    true
}

pub const fn default_client_auth_mode() -> ClientAuthMode {
    ClientAuthMode::None
}

/// The header that carries the CloudFront origin secret (#1975).
pub fn default_origin_gate_header() -> String {
    "x-signal-fish-origin".to_string()
}

pub fn default_token_binding_subprotocol() -> String {
    crate::security::token_binding::TOKEN_BINDING_SUBPROTOCOL_V2.to_string()
}

// =============================================================================
// Metrics Defaults
// =============================================================================

/// Hard memory bound on the dashboard metrics history: at most this many
/// samples are retained regardless of the configured history window.
pub const DASHBOARD_CACHE_HISTORY_MAX_SAMPLES: usize = 720;

pub const fn default_dashboard_cache_refresh_interval_secs() -> u64 {
    5
}

pub const fn default_dashboard_cache_ttl_secs() -> u64 {
    30
}

pub const fn default_dashboard_cache_history_window_secs() -> u64 {
    300
}

pub fn default_dashboard_history_fields() -> Vec<DashboardHistoryField> {
    vec![
        DashboardHistoryField::ActiveRooms,
        DashboardHistoryField::RoomsByGame,
        DashboardHistoryField::PlayerPercentiles,
        DashboardHistoryField::GamePercentiles,
    ]
}

/// Dashboard history field (used by metrics config defaults).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DashboardHistoryField {
    ActiveRooms,
    RoomsByGame,
    PlayerPercentiles,
    GamePercentiles,
    ActiveConnections,
    RoomsCreated,
}

impl DashboardHistoryField {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::ActiveRooms => "active_rooms",
            Self::RoomsByGame => "rooms_by_game",
            Self::PlayerPercentiles => "player_percentiles",
            Self::GamePercentiles => "game_percentiles",
            Self::ActiveConnections => "active_connections",
            Self::RoomsCreated => "rooms_created",
        }
    }
}

impl<'de> Deserialize<'de> for DashboardHistoryField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        let token = raw.trim();

        if token.eq_ignore_ascii_case("active_rooms") || token.eq_ignore_ascii_case("ActiveRooms") {
            Ok(Self::ActiveRooms)
        } else if token.eq_ignore_ascii_case("rooms_by_game")
            || token.eq_ignore_ascii_case("RoomsByGame")
        {
            Ok(Self::RoomsByGame)
        } else if token.eq_ignore_ascii_case("player_percentiles")
            || token.eq_ignore_ascii_case("PlayerPercentiles")
        {
            Ok(Self::PlayerPercentiles)
        } else if token.eq_ignore_ascii_case("game_percentiles")
            || token.eq_ignore_ascii_case("GamePercentiles")
        {
            Ok(Self::GamePercentiles)
        } else if token.eq_ignore_ascii_case("active_connections")
            || token.eq_ignore_ascii_case("ActiveConnections")
        {
            Ok(Self::ActiveConnections)
        } else if token.eq_ignore_ascii_case("rooms_created")
            || token.eq_ignore_ascii_case("RoomsCreated")
        {
            Ok(Self::RoomsCreated)
        } else {
            Err(serde::de::Error::custom(format!(
                "invalid dashboard history field '{raw}', expected one of: active_rooms, rooms_by_game, player_percentiles, game_percentiles, active_connections, rooms_created"
            )))
        }
    }
}

impl fmt::Display for DashboardHistoryField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// =============================================================================
// Coordination Defaults
// =============================================================================

pub const fn default_membership_snapshot_interval_secs() -> u64 {
    30
}

// =============================================================================
// Relay Type Defaults
// =============================================================================

pub fn default_relay_type() -> String {
    "matchbox".to_string() // Legacy integration label; not a transport selector.
}

// =============================================================================
// WebSocket Defaults
// =============================================================================

pub const fn default_enable_batching() -> bool {
    // Latency-first default. Batching holds a latency-sensitive frame for up to
    // `batch_interval_ms`, adding a per-hop delay to real-time relay traffic
    // (issue #198). Opt in (`SIGNAL_FISH__WEBSOCKET__ENABLE_BATCHING=true`) for
    // bulk/throughput deployments that prefer fewer, larger writes.
    false
}

pub const fn default_batch_size() -> usize {
    10 // Max 10 messages per batch
}

pub const fn default_batch_interval_ms() -> u64 {
    16 // One frame at 60fps for minimal latency
}

/// Pre-upgrade HTTP header-read deadline in seconds (issue #518). hyper's
/// 30-second default is inert without an explicitly set `Timer`, so this
/// deadline is applied explicitly on both serve paths. Request headers are
/// small; ten seconds is generous for mobile clients while bounding
/// pre-upgrade slowloris well inside the idle-timeout scale.
pub const fn default_http_header_read_timeout_secs() -> u64 {
    10
}

pub const fn default_auth_timeout_secs() -> u64 {
    10 // Default auth timeout: 10 seconds
}

/// Default post-handshake idle timeout (5 minutes; `0` disables).
///
/// Conservative by construction: the existing server-side activity reaper
/// (`server.ping_timeout`, default 30s) already unregisters any client that
/// stays silent (no `Ping`) for ~30s, so every healthy client heartbeats far
/// more often than this socket-level timeout. 300s therefore only closes
/// zombie sockets whose server-side state was already reaped.
pub const fn default_idle_timeout_secs() -> u64 {
    300
}

/// Default cadence for server-initiated RFC 6455 Ping frames.
pub const fn default_server_ping_interval_secs() -> u64 {
    10
}

/// Default deadline for the matching RFC 6455 Pong frame.
pub const fn default_pong_timeout_secs() -> u64 {
    5
}

/// Default requested TCP send-buffer size for accepted HTTP/WebSocket sockets.
///
/// Keeping the kernel handoff bounded prevents megabytes of already-accepted
/// game data from sitting ahead of a WebSocket Ping or delivery report. Linux
/// reports approximately twice this value because `SO_SNDBUF` includes kernel
/// bookkeeping; 64 KiB therefore leaves about four seconds of data ahead of
/// control traffic on a 256-kbps downstream, below the default 5-second Pong
/// deadline while preserving more bandwidth-delay-product headroom.
pub const fn default_socket_send_buffer_bytes() -> u32 {
    64 * 1_024
}

/// Default per-connection outbound queue capacity (messages).
///
/// Sized to absorb realistic relay bursts (e.g. rollback-netcode input
/// catch-up at 60 Hz) without engaging backpressure: 1024 messages is ~17
/// seconds of headroom at 60 messages/second from a sending peer. Queue slots
/// hold `Arc` pointers, so a generous default costs almost nothing until
/// messages actually queue.
pub const fn default_send_queue_capacity() -> usize {
    1024
}

/// Default per-connection control-plane queue capacity (messages).
///
/// Control traffic is small and drained before data traffic. A dedicated
/// 128-slot lane prevents Pong, errors, and lifecycle messages from waiting
/// behind a saturated game-data queue without allowing unbounded buffering.
pub const fn default_control_queue_capacity() -> usize {
    128
}

/// Default slow-consumer disconnect timeout in milliseconds.
///
/// When a recipient's outbound queue is full, delivery waits up to this long
/// for capacity before the recipient is disconnected as a slow consumer.
/// Messages are never silently dropped: each is delivered, or the
/// unresponsive connection is closed loudly (metric + log + best-effort error
/// frame). 5s tolerates transient stalls (GC pauses, WiFi hiccups) on top of
/// the buffering the queue itself provides, while bounding how long one dead
/// connection can stall senders in the same room.
pub const fn default_slow_consumer_timeout_ms() -> u64 {
    5_000
}

/// Default reliable/control queue sojourn and socket-write progress time.
///
/// The 15-second default bounds stale queued state while leaving ample room for
/// transient client and network stalls.
pub const fn default_max_sojourn_ms() -> u64 {
    15_000
}

/// Default per-connection `RelayStats` emission interval in seconds
/// (`0` disables — the default posture).
///
/// The frame is protocol v3-only and purely diagnostic, so it is opt-in:
/// deployments that want delivery attribution (pairing `GameData.seq` gap
/// detection with `dropped_for_you` / `backpressure_events`) enable it
/// explicitly. Validated to at most 3600 (one hour) — a longer period is
/// indistinguishable from disabled and almost certainly a misconfiguration.
pub const fn default_delivery_stats_interval_secs() -> u64 {
    0
}
