//! Server behavior configuration types.

use super::defaults::{
    default_core_runtimes_min_connections, default_drain_grace_secs, default_empty_room_timeout,
    default_enable_reconnection, default_event_buffer_size, default_heartbeat_throttle_secs,
    default_inactive_room_timeout, default_max_inbound_error_replies, default_max_join_attempts,
    default_max_players, default_max_relay_bytes, default_max_room_creations,
    default_max_room_relay_bytes, default_max_rooms, default_max_rooms_per_game,
    default_max_signal_errors, default_max_signals, default_ping_timeout,
    default_rate_limit_time_window, default_reconnection_window, default_region_id,
    default_room_cleanup_interval,
};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU16;

/// Operational ceiling for a room's reconnection replay ring.
pub const MAX_EVENT_BUFFER_SIZE: usize = 65_536;

/// Server configuration for room and player management.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ServerConfig {
    /// Default maximum players per room
    #[serde(default = "default_max_players")]
    pub default_max_players: u8,
    /// Timeout for client ping responses (seconds)
    #[serde(default = "default_ping_timeout")]
    pub ping_timeout: u64,
    /// Interval for room cleanup task (seconds)
    #[serde(default = "default_room_cleanup_interval")]
    pub room_cleanup_interval: u64,
    /// Grace period between shutdown drain start and forced close 4000 (seconds).
    /// Set to 0 to retain legacy immediate shutdown behavior.
    #[serde(default = "default_drain_grace_secs")]
    pub drain_grace_secs: u64,
    /// Maximum number of rooms per game. Must be `> 0`: a zero cap rejects
    /// every room creation (startup validation rejects it).
    #[serde(default = "default_max_rooms_per_game")]
    pub max_rooms_per_game: usize,
    /// Server-wide ceiling on total live rooms across every game name. Must
    /// be `> 0`: a zero cap rejects every room creation (startup validation
    /// rejects it).
    #[serde(default = "default_max_rooms")]
    pub max_rooms: usize,
    /// Time after creation when empty rooms expire (seconds)
    #[serde(default = "default_empty_room_timeout")]
    pub empty_room_timeout: u64,
    /// Time after last activity when rooms with players or spectators expire (seconds)
    #[serde(default = "default_inactive_room_timeout")]
    pub inactive_room_timeout: u64,
    /// Time window for reconnection after disconnection (seconds). Must be
    /// `> 0`: a zero window expires every reconnection token instantly,
    /// silently disabling reconnection while `enable_reconnection` is true
    /// (startup validation rejects it).
    #[serde(default = "default_reconnection_window")]
    pub reconnection_window: u64,
    /// Number of events to buffer per room for reconnection
    #[serde(default = "default_event_buffer_size")]
    pub event_buffer_size: usize,
    /// Enable player reconnection after disconnection
    #[serde(default = "default_enable_reconnection")]
    pub enable_reconnection: bool,
    /// Threshold for heartbeat throttling (seconds).
    /// Controls how frequently heartbeat timestamps are recorded.
    /// Set to 0 to disable throttling (update on every heartbeat).
    #[serde(
        default = "default_heartbeat_throttle_secs",
        alias = "heartbeat_db_throttle_secs"
    )]
    pub heartbeat_throttle_secs: u64,
    /// Identifier for the deployment region (used in player info and room codes).
    #[serde(default = "default_region_id")]
    pub region_id: String,
    /// Optional prefix prepended to generated room codes.
    #[serde(default)]
    pub room_code_prefix: Option<String>,
    /// Default spectator capacity for newly created rooms (issue #525).
    ///
    /// `null` (the default) derives each room's capacity from its player
    /// ceiling: `2 * max_players` (saturating). A positive value fixes the
    /// capacity for every created room. `0` restores unlimited spectators —
    /// not recommended for multi-tenant deployments, because spectator
    /// fan-out cost grows with the roster and `TOO_MANY_SPECTATORS` becomes
    /// unreachable.
    #[serde(default)]
    pub default_max_spectators: Option<u8>,
    /// Also run one runtime for each CPU, and all connections of a larger room
    /// on the same one (#2021). Needs a Unix system and a binary with the
    /// `core-runtimes` Cargo feature, as release builds have (startup
    /// validation refuses it otherwise).
    #[serde(default)]
    pub core_runtimes: bool,
    /// With `core_runtimes`: a room gets a core thread when it has this many
    /// connections. `2` suits CPUs that no other machine shares. On shared CPUs,
    /// as in a t4g.micro, a room of two is better off without one.
    #[serde(default = "default_core_runtimes_min_connections")]
    pub core_runtimes_min_connections: NonZeroU16,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            default_max_players: default_max_players(),
            ping_timeout: default_ping_timeout(),
            room_cleanup_interval: default_room_cleanup_interval(),
            drain_grace_secs: default_drain_grace_secs(),
            max_rooms_per_game: default_max_rooms_per_game(),
            max_rooms: default_max_rooms(),
            empty_room_timeout: default_empty_room_timeout(),
            inactive_room_timeout: default_inactive_room_timeout(),
            reconnection_window: default_reconnection_window(),
            event_buffer_size: default_event_buffer_size(),
            enable_reconnection: default_enable_reconnection(),
            heartbeat_throttle_secs: default_heartbeat_throttle_secs(),
            region_id: default_region_id(),
            room_code_prefix: None,
            default_max_spectators: None,
            core_runtimes: false,
            core_runtimes_min_connections: default_core_runtimes_min_connections(),
        }
    }
}

/// Rate limiting configuration.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct RateLimitConfig {
    /// Maximum number of room creation requests per time window. Must be
    /// `> 0`: a zero budget rejects every creation (startup validation rejects it).
    #[serde(default = "default_max_room_creations")]
    pub max_room_creations: u32,
    /// Time window for rate limiting (seconds)
    #[serde(default = "default_rate_limit_time_window")]
    pub time_window: u64,
    /// Shared maximum room-creation, seated-join, and spectator-join attempts
    /// per time window. Must be `> 0`: a zero budget rejects every attempt
    /// (startup validation rejects it).
    #[serde(default = "default_max_join_attempts")]
    pub max_join_attempts: u32,
    /// Maximum number of WebRTC signaling messages per time window. Must be
    /// `> 0`: a zero budget rejects every Signal (startup validation rejects it).
    #[serde(default = "default_max_signals")]
    pub max_signals: u32,
    /// Detailed rejected-signal responses before generic rate-limit errors.
    /// Must be `> 0` on the binary config path (startup validation rejects
    /// zero): a zero budget suppresses every detailed rejection immediately.
    #[serde(default = "default_max_signal_errors")]
    pub max_signal_errors: u32,
    /// Per-connection inbound error-reply budget per time window: how many
    /// inbound frames the server will answer with a polite `Error` reply
    /// (malformed, oversized, wrong-state) before closing the connection
    /// with `4006 inbound_rate_limited`. Admitted traffic is bounded by its
    /// own per-kind budgets, so this gate only ever binds amplified
    /// rejections. Must be `> 0` on the binary config path (startup
    /// validation rejects zero): a zero budget closes every connection on
    /// its first rejected frame.
    #[serde(default = "default_max_inbound_error_replies")]
    pub max_inbound_error_replies: u32,
    /// Per-sender game-data relay byte budget per time window. Must be `> 0`
    /// on the binary config path (startup validation rejects zero): a zero
    /// budget rejects every relayed game-data frame, so peers can never
    /// exchange gameplay traffic.
    #[serde(default = "default_max_relay_bytes")]
    pub max_relay_bytes: u64,
    /// Per-room aggregate game-data relay byte budget per time window. Must
    /// be `> 0` on the binary config path (startup validation rejects zero):
    /// a zero budget rejects every relayed game-data frame in every room.
    #[serde(default = "default_max_room_relay_bytes")]
    pub max_room_relay_bytes: u64,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_room_creations: default_max_room_creations(),
            time_window: default_rate_limit_time_window(),
            max_join_attempts: default_max_join_attempts(),
            max_signals: default_max_signals(),
            max_signal_errors: default_max_signal_errors(),
            max_inbound_error_replies: default_max_inbound_error_replies(),
            max_relay_bytes: default_max_relay_bytes(),
            max_room_relay_bytes: default_max_room_relay_bytes(),
        }
    }
}
