use dashmap::mapref::one::RefMut;
use dashmap::DashMap;
use std::sync::Arc;
use tokio::time::{Duration, Instant};
use uuid::Uuid;

/// Initial capacity of the relay path's sharded maps (issue #2017).
///
/// `DashMap::with_capacity` spreads it over every shard when the map is
/// built, so each shard has room for at least 16 entries on a host with up
/// to 16 CPUs (64 shards). Without it, the first key that lands in a shard
/// allocates that shard's table, and which shard a random UUID lands in
/// decides whether a request allocates. The allocation-ceiling tests
/// (`tests/session_plan_allocations.rs`) need the same count on every run.
pub(crate) const SHARDED_MAP_CAPACITY: usize = 1024;

/// Ceiling of `duration` in whole seconds (retry-after fields and log hints).
fn retry_after_secs(duration: &Duration) -> u64 {
    duration
        .as_secs()
        .saturating_add(u64::from(duration.subsec_nanos() > 0))
}

/// Rate limiting configuration
///
/// All budgets use **fixed-window** accounting: each player's counters reset
/// to zero together whenever `time_window` has elapsed since that player's
/// window started. A player can therefore spend the entire budget at the end
/// of one window and again immediately at the start of the next — up to twice
/// the configured count across a window boundary. This differs from the
/// handshake limiter (`crate::auth::rate_limiter`), which trims individual
/// timestamps and so enforces a true sliding "per minute" rate.
#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    /// Maximum number of room creation requests per fixed time window
    pub max_room_creations: u32,
    /// Time window for rate limiting
    pub time_window: Duration,
    /// Shared maximum room-creation, seated-join, and spectator-join attempts
    /// per fixed time window.
    pub max_join_attempts: u32,
    /// Maximum number of WebRTC signaling messages per fixed time window
    pub max_signals: u32,
    /// Per-connection inbound error-reply budget per fixed time window
    /// (issue #518). Counts every polite per-frame reply the connection buys
    /// — an `Error`, `RoomJoinFailed`, `SpectatorJoinFailed`, or
    /// `ReconnectionFailed` refusal, a room-operation or moderation failure
    /// envelope, or the `Pong` answering an application `Ping` — so
    /// one-write-per-reply amplification stays bounded without constraining
    /// admitted high-throughput traffic (which carries its own per-kind
    /// budgets). `0` is a valid explicit total-rejection policy for direct
    /// library construction (the production config path rejects it).
    pub max_inbound_error_replies: u32,
    /// Detailed rejected-signal responses per fixed time window before
    /// generic rate-limit errors.
    pub max_signal_errors: u32,
    /// Per-sender game-data relay byte budget per fixed time window. The
    /// sender-controlled app payload (binary payload length; canonical JSON
    /// length for text lanes) is charged per accepted relay. `0` is a valid
    /// explicit total-rejection policy for direct library construction (the
    /// production config path rejects it).
    pub max_relay_bytes: u64,
    /// Per-room aggregate game-data relay byte budget per fixed time window
    /// (issue #530). Every accepted relay additionally charges its
    /// sender-controlled payload size against the relaying room's window, so
    /// many individually under-budget senders cannot multiply a room's
    /// egress without bound. `0` is a valid explicit total-rejection policy
    /// for direct library construction (the production config path rejects
    /// it).
    pub max_room_relay_bytes: u64,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_room_creations: 5, // per fixed 60-second window
            time_window: Duration::from_secs(60),
            max_join_attempts: 20, // per fixed 60-second window
            max_signals: 600,      // generous for trickle-ICE (~10/sec over the 60s window)
            max_signal_errors: 60, // detailed rejection responses before generic errors
            max_inbound_error_replies: crate::config::defaults::default_max_inbound_error_replies(),
            max_relay_bytes: crate::config::defaults::default_max_relay_bytes(),
            max_room_relay_bytes: crate::config::defaults::default_max_room_relay_bytes(),
        }
    }
}

/// Rate limiter entry for tracking requests
#[derive(Debug, Clone)]
struct RateLimitEntry {
    /// Number of room creation requests in current window
    room_creations: u32,
    /// Number of total join attempts in current window
    join_attempts: u32,
    /// Number of WebRTC signaling messages in current window
    signals: u32,
    /// Number of detailed rejected-signal responses in the current window.
    signal_errors: u32,
    /// Game-data relay bytes charged in the current window.
    relay_bytes: u64,
    /// Budget rejections counted in the current window (issue #526
    /// forensics): feeds the first-rejection and window-summary log lines.
    rejections: PlayerRejectionStats,
    /// Window start time
    window_start: Instant,
}

/// Per-room aggregate relay window state (issue #530).
#[derive(Debug, Clone)]
struct RoomRelayWindow {
    /// Room-aggregate relay bytes charged in the current window.
    relay_bytes: u64,
    /// Ceiling rejections counted in the current window (issue #526
    /// forensics): feeds the room-attributed log lines.
    rejections: u32,
    /// Window start time
    window_start: Instant,
}

impl RoomRelayWindow {
    fn new() -> Self {
        Self {
            relay_bytes: 0,
            rejections: 0,
            window_start: Instant::now(),
        }
    }

    /// Reset the window if enough time has passed (same fixed-window
    /// semantics and boundary-burst trade-off as the per-player budgets).
    ///
    /// Returns the elapsed window's rejection count so the caller can log
    /// the forensics summary before the count is discarded.
    fn maybe_reset_window(&mut self, config: &RateLimitConfig) -> u32 {
        if self.window_start.elapsed() >= config.time_window {
            let rejections = std::mem::take(&mut self.rejections);
            self.relay_bytes = 0;
            self.window_start = Instant::now();
            rejections
        } else {
            0
        }
    }

    /// Count one ceiling rejection. Returns `true` on the window's first.
    fn record_rejection(&mut self) -> bool {
        // Per-window rejections are far below u32::MAX in practice;
        // saturating_add keeps the panic-free arithmetic policy.
        self.rejections = self.rejections.saturating_add(1);
        self.rejections == 1
    }

    /// Charge `bytes` against the room's aggregate relay budget,
    /// all-or-nothing (same contract as the per-sender charge).
    fn try_relay_bytes(&mut self, config: &RateLimitConfig, bytes: u64) -> bool {
        self.maybe_reset_window(config);
        match self.relay_bytes.checked_add(bytes) {
            Some(total) if total <= config.max_room_relay_bytes => {
                self.relay_bytes = total;
                true
            }
            _ => false,
        }
    }

    fn time_until_reset(&self, config: &RateLimitConfig) -> Duration {
        config
            .time_window
            .saturating_sub(self.window_start.elapsed())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoomCreationLimit {
    Creations,
    Joins,
}

/// The player-keyed budgets [`RoomRateLimiter`] enforces (issue #526).
///
/// The room-aggregate relay ceiling is keyed by room, not player, so it keeps
/// its own tally on [`RoomRelayWindow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BudgetKind {
    RoomCreation,
    JoinAttempt,
    Signal,
    SignalError,
    RelayBandwidth,
}

impl BudgetKind {
    /// Stable lowercase label for log fields and stats.
    fn label(self) -> &'static str {
        match self {
            BudgetKind::RoomCreation => "room_creation",
            BudgetKind::JoinAttempt => "join_attempt",
            BudgetKind::Signal => "signal",
            BudgetKind::SignalError => "signal_error",
            BudgetKind::RelayBandwidth => "relay_bandwidth",
        }
    }
}

/// Per-budget rejection counts for one fixed window (issue #526).
///
/// This is the forensics datum: the limiter's global per-kind counters say
/// *that* the server is rejecting, this tally says *who* and *how often*.
/// It lives on the limiter's existing per-player entry, so its cardinality
/// is bounded by the same entry set and cleanup sweep as the budgets
/// themselves — no new unbounded map.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayerRejectionStats {
    /// Room-creation budget rejections in the current window.
    pub room_creations: u32,
    /// Seated/spectator join budget rejections in the current window.
    pub join_attempts: u32,
    /// Signal budget rejections in the current window.
    pub signals: u32,
    /// Detailed-rejection budget rejections in the current window.
    pub signal_errors: u32,
    /// Relay byte budget rejections in the current window.
    pub relay_bandwidth: u32,
}

impl PlayerRejectionStats {
    fn bump(&mut self, kind: BudgetKind) -> bool {
        let count = match kind {
            BudgetKind::RoomCreation => &mut self.room_creations,
            BudgetKind::JoinAttempt => &mut self.join_attempts,
            BudgetKind::Signal => &mut self.signals,
            BudgetKind::SignalError => &mut self.signal_errors,
            BudgetKind::RelayBandwidth => &mut self.relay_bandwidth,
        };
        // Per-window rejections are far below u32::MAX in practice;
        // saturating_add keeps the panic-free arithmetic policy.
        *count = count.saturating_add(1);
        *count == 1
    }

    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Compact `"kind=count"` summary of the nonzero kinds (log field).
    fn summary(&self) -> String {
        let pairs: Vec<String> = [
            (BudgetKind::RoomCreation, self.room_creations),
            (BudgetKind::JoinAttempt, self.join_attempts),
            (BudgetKind::Signal, self.signals),
            (BudgetKind::SignalError, self.signal_errors),
            (BudgetKind::RelayBandwidth, self.relay_bandwidth),
        ]
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(kind, count)| format!("{}={count}", kind.label()))
        .collect();
        pairs.join(", ")
    }
}

impl RateLimitEntry {
    fn new() -> Self {
        Self {
            room_creations: 0,
            join_attempts: 0,
            signals: 0,
            signal_errors: 0,
            relay_bytes: 0,
            rejections: PlayerRejectionStats::default(),
            window_start: Instant::now(),
        }
    }

    /// Reset the rate limit window if enough time has passed.
    ///
    /// Fixed-window semantics: every budget resets together, so a client can
    /// burst up to twice the configured count across a window boundary
    /// (documented trade-off, not a bug).
    ///
    /// Returns the elapsed window's rejection tally so the caller can log
    /// the forensics summary before the counts are discarded.
    fn maybe_reset_window(&mut self, config: &RateLimitConfig) -> PlayerRejectionStats {
        if self.window_start.elapsed() >= config.time_window {
            let rejections = std::mem::take(&mut self.rejections);
            self.room_creations = 0;
            self.join_attempts = 0;
            self.signals = 0;
            self.signal_errors = 0;
            self.relay_bytes = 0;
            self.window_start = Instant::now();
            rejections
        } else {
            PlayerRejectionStats::default()
        }
    }

    /// Count one budget rejection. Returns `true` on the window's first
    /// rejection of `kind` (the caller logs that threshold crossing).
    fn record_rejection(&mut self, kind: BudgetKind) -> bool {
        self.rejections.bump(kind)
    }

    /// Check if room creation is allowed and increment counter
    fn try_room_creation(&mut self, config: &RateLimitConfig) -> Result<(), RoomCreationLimit> {
        self.maybe_reset_window(config);
        if self.room_creations >= config.max_room_creations {
            return Err(RoomCreationLimit::Creations);
        }
        if self.join_attempts >= config.max_join_attempts {
            return Err(RoomCreationLimit::Joins);
        }

        self.room_creations = self.room_creations.saturating_add(1);
        self.join_attempts = self.join_attempts.saturating_add(1);
        Ok(())
    }

    /// Check if join attempt is allowed and increment counter
    fn try_join_attempt(&mut self, config: &RateLimitConfig) -> bool {
        self.maybe_reset_window(config);
        if self.join_attempts < config.max_join_attempts {
            self.join_attempts = self.join_attempts.saturating_add(1);
            true
        } else {
            false
        }
    }

    /// Check if a signaling message is allowed and increment counter
    fn try_signal(&mut self, config: &RateLimitConfig) -> bool {
        self.maybe_reset_window(config);
        if self.signals < config.max_signals {
            self.signals = self.signals.saturating_add(1);
            true
        } else {
            false
        }
    }

    /// Check if a signaling message would be allowed without incrementing.
    fn signal_available(&mut self, config: &RateLimitConfig) -> bool {
        self.maybe_reset_window(config);
        self.signals < config.max_signals
    }

    /// Charge `bytes` against the sender's relay budget.
    ///
    /// The charge is all-or-nothing: an over-budget frame neither partially
    /// consumes the window's remaining bytes nor advances the counter past
    /// the cap, so observability reflects exactly what was admitted. An
    /// arithmetic overflow of the counter (only reachable with a `u64::MAX`
    /// budget) rejects rather than wrapping.
    fn try_relay_bytes(&mut self, config: &RateLimitConfig, budget: u64, bytes: u64) -> bool {
        self.maybe_reset_window(config);
        match self.relay_bytes.checked_add(bytes) {
            Some(total) if total <= budget => {
                self.relay_bytes = total;
                true
            }
            _ => false,
        }
    }

    /// Reserve one detailed rejected-signal response.
    fn try_signal_error(&mut self, config: &RateLimitConfig) -> bool {
        self.maybe_reset_window(config);
        if self.signal_errors < config.max_signal_errors {
            self.signal_errors = self.signal_errors.saturating_add(1);
            true
        } else {
            false
        }
    }

    /// Get remaining time until window resets
    fn time_until_reset(&self, config: &RateLimitConfig) -> Duration {
        let elapsed = self.window_start.elapsed();
        // Use saturating_sub to handle potential Duration underflow safely
        config.time_window.saturating_sub(elapsed)
    }
}

/// Per-application relay policy resolved from an authenticated allowlist
/// entry (issue #530).
///
/// [`AppRelayPolicy::max_relay_bytes`] is `Some` only when the allowlist
/// entry overrides the server-wide `rate_limit.max_relay_bytes` default.
/// Open-policy application contexts never carry an override: their
/// application identity is a client-chosen, unauthenticated label, so it
/// must not be able to move the server-wide budget.
///
/// The override changes only the budget **value** applied to a sender's
/// charge. The fixed window itself stays anchored to the sender's player ID,
/// so rotating application identities cannot reset or fork a sender's
/// window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppRelayPolicy {
    /// The authenticated application's resolved UUID (attribution key for
    /// the admitted-bytes surface).
    pub app_id: Uuid,
    /// Per-app override of the server-wide `rate_limit.max_relay_bytes`.
    pub max_relay_bytes: Option<u64>,
}

/// Rate limiter for room operations.
///
/// Fixed-window accounting per [`RateLimitConfig`]: all of a player's
/// budgets reset together when the window elapses, so a boundary burst can
/// spend up to twice the configured count across adjacent windows. The
/// handshake limiter in `crate::auth::rate_limiter` is separately enforced
/// as a sliding window.
///
/// The windows live in sharded maps (issue #2017). A check locks only its
/// own shard, for a short synchronous step, so relayed frames of different
/// players and rooms do not queue behind one server-wide lock.
pub struct RoomRateLimiter {
    config: RateLimitConfig,
    /// Rate limit entries by player ID
    entries: DashMap<Uuid, RateLimitEntry>,
    /// Per-room aggregate relay windows by room ID (issue #530)
    room_entries: DashMap<Uuid, RoomRelayWindow>,
    metrics: Option<Arc<crate::metrics::ServerMetrics>>,
    /// Test seam: while a test holds it for writing, every check and the
    /// cleanup sweep wait before they touch the maps.
    #[cfg(test)]
    test_gate: tokio::sync::RwLock<()>,
}

impl RoomRateLimiter {
    pub fn new(config: RateLimitConfig) -> Self {
        Self::new_inner(config, None)
    }

    fn new_inner(
        mut config: RateLimitConfig,
        metrics: Option<Arc<crate::metrics::ServerMetrics>>,
    ) -> Self {
        // This type is a public library API, so preserve a usable invariant
        // when callers bypass the binary configuration validator.
        if config.time_window.is_zero() {
            config.time_window = Duration::from_secs(1);
        }
        Self {
            config,
            entries: DashMap::with_capacity(SHARDED_MAP_CAPACITY),
            room_entries: DashMap::with_capacity(SHARDED_MAP_CAPACITY),
            metrics,
            #[cfg(test)]
            test_gate: tokio::sync::RwLock::new(()),
        }
    }

    pub(crate) fn with_metrics(
        config: RateLimitConfig,
        metrics: Arc<crate::metrics::ServerMetrics>,
    ) -> Self {
        Self::new_inner(config, Some(metrics))
    }

    fn record_rejection(&self, kind: crate::metrics::RateLimitRejection) {
        if let Some(metrics) = &self.metrics {
            metrics.record_rate_limit_rejection(kind);
        }
    }

    /// Log the first budget rejection of a window at info level (issue #526).
    ///
    /// Rate-limit rejections otherwise surface only as global per-kind
    /// counters and client-visible errors, so "this player is flooding
    /// signals" could not be attributed in a default-verbosity incident
    /// review. The first rejection crosses that threshold; repeats stay
    /// silent and are summarized when the window rolls over.
    fn log_first_rejection(&self, player_id: &Uuid, kind: BudgetKind, retry_after: Duration) {
        tracing::info!(
            player_id = %player_id,
            budget = kind.label(),
            window_reset_in_secs = retry_after_secs(&retry_after),
            "Player exceeded a rate budget"
        );
    }

    /// Log one elapsed window's rejection summary at info level (issue #526).
    ///
    /// Emitted from the next enforcement call after the window rolls over,
    /// so a flooding player costs at most one first-rejection line per
    /// exceeded budget plus one summary line per window, and the limiter
    /// needs no extra timers, maps, or cardinality budget.
    fn log_window_summary(&self, player_id: &Uuid, elapsed: &PlayerRejectionStats) {
        if elapsed.is_empty() {
            return;
        }
        tracing::info!(
            player_id = %player_id,
            budgets = %elapsed.summary(),
            "Player rate budget rejections in the elapsed window"
        );
    }

    /// Run the fixed-window rollover for `player_id`'s entry and log the
    /// elapsed window's rejection summary. Every enforcement path starts
    /// here so summaries never fire outside the limiter's own lock step.
    ///
    /// The returned entry holds its shard lock: callers finish their
    /// synchronous step and drop it without awaiting.
    async fn begin_player_check(&self, player_id: &Uuid) -> RefMut<'_, Uuid, RateLimitEntry> {
        self.wait_for_test_gate().await;
        let mut entry = self
            .entries
            .entry(*player_id)
            .or_insert_with(RateLimitEntry::new);
        let elapsed = entry.maybe_reset_window(&self.config);
        self.log_window_summary(player_id, &elapsed);
        entry
    }

    /// Hold every check and the cleanup sweep at their start until the
    /// returned guard drops.
    #[cfg(test)]
    pub(crate) async fn hold_player_entries_for_test(&self) -> impl Drop + '_ {
        self.test_gate.write().await
    }

    #[cfg(test)]
    async fn wait_for_test_gate(&self) {
        drop(self.test_gate.read().await);
    }

    #[cfg(not(test))]
    #[allow(clippy::unused_async)]
    async fn wait_for_test_gate(&self) {}

    /// Check if a room creation request is allowed for the given player
    pub async fn check_room_creation(&self, player_id: &Uuid) -> Result<(), RateLimitError> {
        let mut entry = self.begin_player_check(player_id).await;

        match entry.try_room_creation(&self.config) {
            Ok(()) => Ok(()),
            Err(limit) => {
                let retry_after = entry.time_until_reset(&self.config);
                let (kind, error) = match limit {
                    RoomCreationLimit::Creations => (
                        crate::metrics::RateLimitRejection::RoomCreation,
                        RateLimitError::RoomCreationLimitExceeded { retry_after },
                    ),
                    RoomCreationLimit::Joins => (
                        crate::metrics::RateLimitRejection::JoinAttempt,
                        RateLimitError::JoinLimitExceeded { retry_after },
                    ),
                };
                let budget = match limit {
                    RoomCreationLimit::Creations => BudgetKind::RoomCreation,
                    RoomCreationLimit::Joins => BudgetKind::JoinAttempt,
                };
                if entry.record_rejection(budget) {
                    self.log_first_rejection(player_id, budget, retry_after);
                }
                self.record_rejection(kind);
                Err(error)
            }
        }
    }

    /// Check if a seated or spectator join attempt is allowed for the player.
    pub async fn check_join_attempt(&self, player_id: &Uuid) -> Result<(), RateLimitError> {
        let mut entry = self.begin_player_check(player_id).await;

        if entry.try_join_attempt(&self.config) {
            Ok(())
        } else {
            let reset_time = entry.time_until_reset(&self.config);
            if entry.record_rejection(BudgetKind::JoinAttempt) {
                self.log_first_rejection(player_id, BudgetKind::JoinAttempt, reset_time);
            }
            self.record_rejection(crate::metrics::RateLimitRejection::JoinAttempt);
            Err(RateLimitError::JoinLimitExceeded {
                retry_after: reset_time,
            })
        }
    }

    /// Check if a WebRTC signaling message is allowed for the given player
    pub async fn check_signal(&self, player_id: &Uuid) -> Result<(), RateLimitError> {
        let mut entry = self.begin_player_check(player_id).await;

        if entry.try_signal(&self.config) {
            Ok(())
        } else {
            let reset_time = entry.time_until_reset(&self.config);
            if entry.record_rejection(BudgetKind::Signal) {
                self.log_first_rejection(player_id, BudgetKind::Signal, reset_time);
            }
            self.record_rejection(crate::metrics::RateLimitRejection::Signal);
            Err(RateLimitError::SignalLimitExceeded {
                retry_after: reset_time,
            })
        }
    }

    /// Check if a WebRTC signaling message would be allowed without consuming a slot.
    ///
    /// This is only a preflight; callers must still use [`Self::check_signal`]
    /// immediately before dispatch because another task can consume the final
    /// slot between the preflight and the send. It consumes no budget slot,
    /// but it DOES record its rejection: a failed preflight means the caller
    /// drops the event right here (the consuming check is never reached), so
    /// this gate owns that drop's attribution. Whichever gate fires, a dropped
    /// fan-out is counted exactly once.
    pub async fn check_signal_available(&self, player_id: &Uuid) -> Result<(), RateLimitError> {
        let mut entry = self.begin_player_check(player_id).await;

        if entry.signal_available(&self.config) {
            Ok(())
        } else {
            let reset_time = entry.time_until_reset(&self.config);
            if entry.record_rejection(BudgetKind::Signal) {
                self.log_first_rejection(player_id, BudgetKind::Signal, reset_time);
            }
            self.record_rejection(crate::metrics::RateLimitRejection::Signal);
            Err(RateLimitError::SignalLimitExceeded {
                retry_after: reset_time,
            })
        }
    }

    /// Reserve a detailed rejected-signal response for the given player.
    pub async fn check_signal_error(&self, player_id: &Uuid) -> Result<(), RateLimitError> {
        let mut entry = self.begin_player_check(player_id).await;

        if entry.try_signal_error(&self.config) {
            Ok(())
        } else {
            let reset_time = entry.time_until_reset(&self.config);
            if entry.record_rejection(BudgetKind::SignalError) {
                self.log_first_rejection(player_id, BudgetKind::SignalError, reset_time);
            }
            self.record_rejection(crate::metrics::RateLimitRejection::SignalError);
            Err(RateLimitError::SignalErrorLimitExceeded {
                retry_after: reset_time,
            })
        }
    }

    /// Charge `bytes` of game-data relay payload against the player's window
    /// budget.
    ///
    /// Called once per accepted relayed frame with the sender-controlled
    /// payload size, before the fan-out is dispatched. A rejection means the
    /// frame is not relayed at all; the caller owns the wire error.
    ///
    /// `app` carries the sender's resolved allowlist policy (issue #530):
    /// when it overrides `max_relay_bytes`, that budget is enforced for this
    /// sender's charges instead of the server-wide default. The fixed window
    /// is anchored to `player_id` either way.
    pub async fn check_relay_bytes(
        &self,
        player_id: &Uuid,
        bytes: u64,
        app: Option<AppRelayPolicy>,
    ) -> Result<(), RateLimitError> {
        let budget = app
            .and_then(|policy| policy.max_relay_bytes)
            .unwrap_or(self.config.max_relay_bytes);
        let mut entry = self.begin_player_check(player_id).await;

        if entry.try_relay_bytes(&self.config, budget, bytes) {
            Ok(())
        } else {
            let reset_time = entry.time_until_reset(&self.config);
            if entry.record_rejection(BudgetKind::RelayBandwidth) {
                self.log_first_rejection(player_id, BudgetKind::RelayBandwidth, reset_time);
            }
            self.record_rejection(crate::metrics::RateLimitRejection::RelayBandwidth);
            Err(RateLimitError::RelayLimitExceeded {
                retry_after: reset_time,
            })
        }
    }

    /// Charge `bytes` of game-data relay payload against the relaying room's
    /// aggregate window budget (issue #530).
    ///
    /// Called once per accepted relayed frame, after the sender's own budget
    /// admitted it, so a frame dropped by its sender's budget never drains
    /// its room's ceiling. A rejection means the frame is not relayed at
    /// all; the caller owns the wire error.
    pub async fn check_room_relay_bytes(
        &self,
        room_id: &Uuid,
        bytes: u64,
    ) -> Result<(), RateLimitError> {
        self.wait_for_test_gate().await;
        let mut entry = self
            .room_entries
            .entry(*room_id)
            .or_insert_with(RoomRelayWindow::new);
        let elapsed_rejections = entry.maybe_reset_window(&self.config);
        if elapsed_rejections > 0 {
            tracing::info!(
                room_id = %room_id,
                budget = "room_relay_bytes",
                rejections = elapsed_rejections,
                "Room relay ceiling rejections in the elapsed window"
            );
        }

        if entry.try_relay_bytes(&self.config, bytes) {
            Ok(())
        } else {
            let reset_time = entry.time_until_reset(&self.config);
            if entry.record_rejection() {
                tracing::info!(
                    room_id = %room_id,
                    budget = "room_relay_bytes",
                    window_reset_in_secs = retry_after_secs(&reset_time),
                    "Room exceeded the aggregate relay byte ceiling"
                );
            }
            self.record_rejection(crate::metrics::RateLimitRejection::RelayRoomBandwidth);
            Err(RateLimitError::RoomRelayLimitExceeded {
                retry_after: reset_time,
            })
        }
    }

    /// Clean up old entries to prevent memory leaks
    pub async fn cleanup_old_entries(&self) {
        let now = Instant::now();
        // Remove entries that haven't been used for 2x the time window
        let cleanup_threshold = self.config.time_window.saturating_mul(2);

        self.wait_for_test_gate().await;
        self.entries
            .retain(|_, entry| now.duration_since(entry.window_start) < cleanup_threshold);
        self.room_entries
            .retain(|_, entry| now.duration_since(entry.window_start) < cleanup_threshold);
    }

    /// Period of the background cleanup sweep.
    ///
    /// Public embedders retain a one-second minimum cleanup cadence, including
    /// when they construct a limiter with a zero window.
    fn cleanup_interval(&self) -> Duration {
        self.config.time_window.max(Duration::from_secs(1))
    }

    /// Start a background task to periodically clean up old entries
    pub fn start_cleanup_task(
        self: Arc<Self>,
    ) -> Result<tokio::task::JoinHandle<()>, tokio::runtime::TryCurrentError> {
        let cleanup_interval = self.cleanup_interval();
        let rate_limiter = Arc::downgrade(&self);
        let runtime = tokio::runtime::Handle::try_current()?;
        Ok(runtime.spawn(Self::cleanup_task(rate_limiter, cleanup_interval)))
    }

    async fn cleanup_task(rate_limiter: std::sync::Weak<Self>, cleanup_interval: Duration) {
        let mut interval = crate::deadline::interval(cleanup_interval);
        loop {
            interval.tick().await;
            let Some(rate_limiter) = rate_limiter.upgrade() else {
                break;
            };
            rate_limiter.cleanup_old_entries().await;
        }
    }

    /// Get current stats for a player (for debugging/monitoring)
    pub async fn get_player_stats(&self, player_id: &Uuid) -> Option<PlayerRateStats> {
        self.entries.get(player_id).map(|entry| {
            if entry.window_start.elapsed() >= self.config.time_window {
                PlayerRateStats {
                    room_creations: 0,
                    join_attempts: 0,
                    signals: 0,
                    signal_errors: 0,
                    relay_bytes: 0,
                    rejections: PlayerRejectionStats::default(),
                    time_until_reset: Duration::ZERO,
                }
            } else {
                PlayerRateStats {
                    room_creations: entry.room_creations,
                    join_attempts: entry.join_attempts,
                    signals: entry.signals,
                    signal_errors: entry.signal_errors,
                    relay_bytes: entry.relay_bytes,
                    rejections: entry.rejections,
                    time_until_reset: entry.time_until_reset(&self.config),
                }
            }
        })
    }
}

/// Rate limiting errors
#[derive(Debug, Clone)]
pub enum RateLimitError {
    RoomCreationLimitExceeded {
        retry_after: Duration,
    },
    JoinLimitExceeded {
        retry_after: Duration,
    },
    SignalLimitExceeded {
        retry_after: Duration,
    },
    SignalErrorLimitExceeded {
        retry_after: Duration,
    },
    RelayLimitExceeded {
        retry_after: Duration,
    },
    /// The relaying room's aggregate byte ceiling was exhausted (issue
    /// #530), even though the sender's own budget had room for the frame.
    RoomRelayLimitExceeded {
        retry_after: Duration,
    },
}

impl std::fmt::Display for RateLimitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RoomCreationLimitExceeded { retry_after } => {
                write!(
                    f,
                    "Room creation rate limit exceeded. Try again in {} seconds.",
                    retry_after_secs(retry_after)
                )
            }
            Self::JoinLimitExceeded { retry_after } => {
                write!(
                    f,
                    "Join attempt rate limit exceeded. Try again in {} seconds.",
                    retry_after_secs(retry_after)
                )
            }
            Self::SignalLimitExceeded { retry_after } => {
                write!(
                    f,
                    "Signaling rate limit exceeded. Try again in {} seconds.",
                    retry_after_secs(retry_after)
                )
            }
            Self::SignalErrorLimitExceeded { retry_after } => {
                write!(
                    f,
                    "Too many rejected signaling messages; further rejections are reported \
                     without detail until the window resets. Valid signals are still relayed. \
                     Try again in {} seconds.",
                    retry_after_secs(retry_after)
                )
            }
            Self::RelayLimitExceeded { retry_after } => {
                write!(
                    f,
                    "Game data relay bandwidth limit exceeded. Try again in {} seconds.",
                    retry_after_secs(retry_after)
                )
            }
            Self::RoomRelayLimitExceeded { retry_after } => {
                write!(
                    f,
                    "Room game data relay bandwidth limit exceeded. Try again in {} seconds.",
                    retry_after_secs(retry_after)
                )
            }
        }
    }
}

impl std::error::Error for RateLimitError {}

/// Statistics for a player's rate limiting
#[derive(Debug, Clone)]
pub struct PlayerRateStats {
    pub room_creations: u32,
    pub join_attempts: u32,
    pub signals: u32,
    pub signal_errors: u32,
    pub relay_bytes: u64,
    /// Budget rejections recorded in the player's current fixed window
    /// (issue #526 forensics), per budget kind.
    pub rejections: PlayerRejectionStats,
    pub time_until_reset: Duration,
}

/// Per-connection inbound error-reply budget (issue #518).
///
/// One fixed-window gate per WebSocket connection, charged for every polite
/// per-frame reply the connection buys — an `Error`, `RoomJoinFailed`,
/// `SpectatorJoinFailed`, or `ReconnectionFailed` refusal, a room-operation
/// or moderation failure envelope, or the `Pong` answering an application
/// `Ping`. Those 1:1 replies are the
/// amplification channel: a frame that costs the attacker one write must not
/// be able to buy unlimited server work and one reply each. Every *admitted*
/// message kind already carries its own budget (signals, joins, room
/// creations, relay bytes), so honest high-throughput clients never touch
/// this gate. An exhausted budget closes the connection with
/// `4006 inbound_rate_limited` instead of replying again. The gate follows
/// the physical connection across a reconnect identity swap, so a same-socket
/// refuser cannot multiply it.
#[derive(Debug)]
pub struct ErrorReplyGate {
    limit: u32,
    window: Duration,
    window_start: Instant,
    charged: u32,
    exhaustion_reported: bool,
}

impl ErrorReplyGate {
    pub fn new(limit: u32, window: Duration) -> Self {
        Self {
            limit,
            window,
            window_start: Instant::now(),
            charged: 0,
            exhaustion_reported: false,
        }
    }

    /// Charge one polite error reply. `false` means the fixed window is
    /// exhausted and the connection must close instead of replying.
    pub fn charge(&mut self, now: Instant) -> bool {
        if self.limit == 0 {
            return false;
        }
        if now.duration_since(self.window_start) >= self.window {
            self.window_start = now;
            self.charged = 0;
            self.exhaustion_reported = false;
        }
        if self.charged >= self.limit {
            return false;
        }
        // The `charged >= limit` guard above bounds this increment, so
        // saturation is unreachable; it exists to keep the panic-free
        // arithmetic policy (clippy::arithmetic_side_effects) satisfied.
        self.charged = self.charged.saturating_add(1);
        true
    }

    /// One-shot exhaustion reporting: returns `true` only for the first
    /// exhaustion observation since the last window reset, so the rejection
    /// metric and farewell fire once per exhaustion event, not once per
    /// withheld reply while the close is landing.
    pub fn report_exhaustion(&mut self) -> bool {
        if self.exhaustion_reported {
            return false;
        }
        self.exhaustion_reported = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_config() -> RateLimitConfig {
        RateLimitConfig {
            max_room_creations: 2,
            time_window: Duration::from_millis(100),
            max_join_attempts: 3,
            max_signals: 2,
            max_signal_errors: 2,
            max_inbound_error_replies: 5,
            max_relay_bytes: 1000,
            max_room_relay_bytes: 1000,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_room_creation_rate_limit() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let player_id = Uuid::new_v4();

        // First two creations should succeed
        assert!(limiter.check_room_creation(&player_id).await.is_ok());
        assert!(limiter.check_room_creation(&player_id).await.is_ok());

        // Third should fail
        assert!(limiter.check_room_creation(&player_id).await.is_err());

        // Wait for window to reset
        tokio::time::advance(Duration::from_millis(150)).await;

        // Should work again
        assert!(limiter.check_room_creation(&player_id).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_join_attempt_rate_limit() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let player_id = Uuid::new_v4();

        // First three attempts should succeed
        assert!(limiter.check_join_attempt(&player_id).await.is_ok());
        assert!(limiter.check_join_attempt(&player_id).await.is_ok());
        assert!(limiter.check_join_attempt(&player_id).await.is_ok());

        // Fourth should fail
        assert!(limiter.check_join_attempt(&player_id).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn test_signal_rate_limit() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let player_id = Uuid::new_v4();

        // First two signals should succeed (max_signals = 2).
        assert!(limiter.check_signal(&player_id).await.is_ok());
        assert!(limiter.check_signal(&player_id).await.is_ok());

        // Third should fail.
        assert!(limiter.check_signal(&player_id).await.is_err());

        // Wait for window to reset, then it should work again.
        tokio::time::advance(Duration::from_millis(150)).await;
        assert!(limiter.check_signal(&player_id).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_signal_available_preflight_does_not_consume_signal_budget() {
        let metrics = Arc::new(crate::metrics::ServerMetrics::new());
        let limiter = RoomRateLimiter::with_metrics(create_test_config(), Arc::clone(&metrics));
        let player_id = Uuid::new_v4();

        assert!(limiter.check_signal_available(&player_id).await.is_ok());
        assert_eq!(
            limiter
                .get_player_stats(&player_id)
                .await
                .expect("preflight creates stats entry")
                .signals,
            0,
            "preflight must not consume a valid-signal slot"
        );

        assert!(limiter.check_signal(&player_id).await.is_ok());
        assert!(limiter.check_signal(&player_id).await.is_ok());
        assert!(limiter.check_signal_available(&player_id).await.is_err());
        assert_eq!(
            limiter
                .get_player_stats(&player_id)
                .await
                .expect("stats remain available")
                .signals,
            2,
            "over-budget preflight must still leave consumed count unchanged"
        );
        // The preflight consumes no slot, but a failed preflight IS a drop:
        // the caller returns immediately and its consuming check is never
        // reached, so this gate owns the attribution. Whichever gate fires,
        // each dropped event counts exactly once.
        assert_eq!(
            metrics.snapshot().await.rate_limiting.signal_rejections,
            1,
            "a preflight-dropped fan-out is attributed exactly once"
        );
        assert!(limiter.check_signal(&player_id).await.is_err());
        assert_eq!(
            metrics.snapshot().await.rate_limiting.signal_rejections,
            2,
            "a consuming-check-dropped event adds its own single attribution"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_signal_limit_independent_per_player() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let player1 = Uuid::new_v4();
        let player2 = Uuid::new_v4();

        // Exhaust player1's signal budget.
        assert!(limiter.check_signal(&player1).await.is_ok());
        assert!(limiter.check_signal(&player1).await.is_ok());
        assert!(limiter.check_signal(&player1).await.is_err());

        // player2 is unaffected.
        assert!(limiter.check_signal(&player2).await.is_ok());
        assert!(limiter.check_signal(&player2).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_signal_limit_independent_of_join_budget() {
        // Signals do not consume the join/creation budget and vice versa.
        let limiter = RoomRateLimiter::new(create_test_config());
        let player_id = Uuid::new_v4();

        assert!(limiter.check_signal(&player_id).await.is_ok());
        assert!(limiter.check_signal(&player_id).await.is_ok());
        assert!(limiter.check_signal(&player_id).await.is_err());

        // Join budget is untouched.
        assert!(limiter.check_join_attempt(&player_id).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_signal_error_limit_is_separate_from_valid_signal_budget() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let player_id = Uuid::new_v4();

        assert!(limiter.check_signal_error(&player_id).await.is_ok());
        assert!(limiter.check_signal_error(&player_id).await.is_ok());
        assert!(limiter.check_signal_error(&player_id).await.is_err());

        assert!(limiter.check_signal(&player_id).await.is_ok());
        assert!(limiter.check_signal(&player_id).await.is_ok());
        assert!(limiter.check_signal(&player_id).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn relay_byte_budget_rejects_only_over_budget_frames() {
        let metrics = Arc::new(crate::metrics::ServerMetrics::new());
        let limiter = RoomRateLimiter::with_metrics(create_test_config(), Arc::clone(&metrics));
        let player_id = Uuid::new_v4();

        // Fill the 1000-byte window to exactly the cap.
        assert!(limiter
            .check_relay_bytes(&player_id, 600, None)
            .await
            .is_ok());
        assert!(limiter
            .check_relay_bytes(&player_id, 400, None)
            .await
            .is_ok());

        // One more byte is rejected without consuming anything.
        assert!(matches!(
            limiter.check_relay_bytes(&player_id, 1, None).await,
            Err(RateLimitError::RelayLimitExceeded { .. })
        ));
        assert_eq!(
            limiter
                .get_player_stats(&player_id)
                .await
                .expect("stats entry exists")
                .relay_bytes,
            1000,
            "a rejected charge must be all-or-nothing"
        );

        // The window reset restores the full budget.
        tokio::time::advance(Duration::from_millis(150)).await;
        assert!(limiter
            .check_relay_bytes(&player_id, 1000, None)
            .await
            .is_ok());
        assert_eq!(
            metrics
                .snapshot()
                .await
                .rate_limiting
                .relay_bandwidth_rejections,
            1,
            "only the over-budget frame is attributed"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn relay_byte_budget_is_independent_per_player_and_of_other_budgets() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let sender = Uuid::new_v4();
        let other = Uuid::new_v4();

        assert!(limiter.check_relay_bytes(&sender, 1000, None).await.is_ok());
        assert!(limiter.check_relay_bytes(&sender, 1, None).await.is_err());

        // Another sender's budget is untouched, and neither counting budget
        // moved for either player.
        assert!(limiter.check_relay_bytes(&other, 1, None).await.is_ok());
        assert!(limiter.check_signal(&sender).await.is_ok());
        let stats = limiter
            .get_player_stats(&other)
            .await
            .expect("stats entry exists");
        assert_eq!((stats.signals, stats.relay_bytes), (0, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn relay_byte_budget_zero_is_an_explicit_total_rejection_policy() {
        let limiter = RoomRateLimiter::new(RateLimitConfig {
            max_relay_bytes: 0,
            ..create_test_config()
        });
        let player_id = Uuid::new_v4();

        assert!(matches!(
            limiter.check_relay_bytes(&player_id, 1, None).await,
            Err(RateLimitError::RelayLimitExceeded { .. })
        ));
        assert!(!RateLimitError::RelayLimitExceeded {
            retry_after: Duration::from_secs(1)
        }
        .to_string()
        .is_empty());
    }

    /// A per-app override (#530) replaces the server-wide budget value for
    /// that app's senders: a tighter override rejects under the global cap,
    /// a looser one admits past it, and senders without an override keep the
    /// global budget.
    #[tokio::test(start_paused = true)]
    async fn per_app_relay_budget_override_replaces_the_global_budget_value() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let tiered = Uuid::new_v4();
        let premium = Uuid::new_v4();
        let default = Uuid::new_v4();
        let trial_policy = AppRelayPolicy {
            app_id: Uuid::new_v4(),
            max_relay_bytes: Some(300),
        };
        let premium_policy = AppRelayPolicy {
            app_id: Uuid::new_v4(),
            max_relay_bytes: Some(5000),
        };

        // The trial tier's tighter override rejects at 300 of the global 1000.
        assert!(limiter
            .check_relay_bytes(&tiered, 300, Some(trial_policy))
            .await
            .is_ok());
        assert!(matches!(
            limiter
                .check_relay_bytes(&tiered, 1, Some(trial_policy))
                .await,
            Err(RateLimitError::RelayLimitExceeded { .. })
        ));

        // The premium tier's looser override admits past the global 1000.
        assert!(limiter
            .check_relay_bytes(&premium, 5000, Some(premium_policy))
            .await
            .is_ok());
        assert!(matches!(
            limiter
                .check_relay_bytes(&premium, 1, Some(premium_policy))
                .await,
            Err(RateLimitError::RelayLimitExceeded { .. })
        ));

        // No override keeps the global budget.
        assert!(limiter
            .check_relay_bytes(&default, 1000, None)
            .await
            .is_ok());
        assert!(limiter.check_relay_bytes(&default, 1, None).await.is_err());
    }

    /// The override changes only the budget value: the fixed window stays
    /// anchored to the player, so switching to a looser app identity cannot
    /// reset or fork a sender's already-charged window.
    #[tokio::test(start_paused = true)]
    async fn per_app_override_never_resets_or_forks_the_sender_window() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let player_id = Uuid::new_v4();
        let tight = AppRelayPolicy {
            app_id: Uuid::new_v4(),
            max_relay_bytes: Some(300),
        };
        let loose = AppRelayPolicy {
            app_id: Uuid::new_v4(),
            max_relay_bytes: Some(5000),
        };

        assert!(limiter
            .check_relay_bytes(&player_id, 300, Some(tight))
            .await
            .is_ok());

        // The same player under a looser app identity still owns the 300
        // already charged: the window admits 4700 more (to the loose
        // override's 5000), not a fresh 5000-byte window.
        assert!(limiter
            .check_relay_bytes(&player_id, 4700, Some(loose))
            .await
            .is_ok());
        assert!(limiter
            .check_relay_bytes(&player_id, 1, Some(loose))
            .await
            .is_err());
        assert_eq!(
            limiter
                .get_player_stats(&player_id)
                .await
                .expect("stats entry exists")
                .relay_bytes,
            5000
        );
    }

    #[tokio::test(start_paused = true)]
    async fn relay_byte_budget_saturates_without_overflow() {
        let limiter = RoomRateLimiter::new(RateLimitConfig {
            max_relay_bytes: u64::MAX,
            ..create_test_config()
        });
        let player_id = Uuid::new_v4();

        assert!(limiter
            .check_relay_bytes(&player_id, u64::MAX, None)
            .await
            .is_ok());
        assert!(limiter
            .check_relay_bytes(&player_id, 1, None)
            .await
            .is_err());
        assert_eq!(
            limiter
                .get_player_stats(&player_id)
                .await
                .expect("stats entry exists")
                .relay_bytes,
            u64::MAX
        );
    }

    /// The room ceiling (#530) aggregates the whole room's submit volume:
    /// successive charges jointly exhaust the room's window, the over-budget
    /// charge is rejected all-or-nothing, and the window reset restores the
    /// ceiling. In production each charge comes from a possibly different
    /// sender routed into the same room.
    #[tokio::test(start_paused = true)]
    async fn room_relay_byte_budget_rejects_only_over_budget_frames() {
        let metrics = Arc::new(crate::metrics::ServerMetrics::new());
        let limiter = RoomRateLimiter::with_metrics(create_test_config(), Arc::clone(&metrics));
        let room_id = Uuid::new_v4();

        // Two senders jointly fill the 1000-byte room window.
        assert!(limiter.check_room_relay_bytes(&room_id, 600).await.is_ok());
        assert!(limiter.check_room_relay_bytes(&room_id, 400).await.is_ok());

        // One more byte is rejected without consuming anything.
        assert!(matches!(
            limiter.check_room_relay_bytes(&room_id, 1).await,
            Err(RateLimitError::RoomRelayLimitExceeded { .. })
        ));

        // The window reset restores the full ceiling.
        tokio::time::advance(Duration::from_millis(150)).await;
        assert!(limiter.check_room_relay_bytes(&room_id, 1000).await.is_ok());
        assert_eq!(
            metrics
                .snapshot()
                .await
                .rate_limiting
                .relay_room_bandwidth_rejections,
            1,
            "only the over-budget frame is attributed"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn room_relay_byte_budget_is_independent_per_room_and_of_sender_budgets() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let (room_a, room_b, sender) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());

        assert!(limiter.check_room_relay_bytes(&room_a, 1000).await.is_ok());
        assert!(limiter.check_room_relay_bytes(&room_a, 1).await.is_err());

        // Another room's ceiling is untouched, and the sender's own byte
        // budget did not move.
        assert!(limiter.check_room_relay_bytes(&room_b, 1).await.is_ok());
        assert!(limiter.check_relay_bytes(&sender, 1000, None).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn room_relay_byte_budget_zero_is_an_explicit_total_rejection_policy() {
        let limiter = RoomRateLimiter::new(RateLimitConfig {
            max_room_relay_bytes: 0,
            ..create_test_config()
        });
        let room_id = Uuid::new_v4();

        assert!(matches!(
            limiter.check_room_relay_bytes(&room_id, 1).await,
            Err(RateLimitError::RoomRelayLimitExceeded { .. })
        ));
        assert!(!RateLimitError::RoomRelayLimitExceeded {
            retry_after: Duration::from_secs(1)
        }
        .to_string()
        .is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn room_relay_byte_budget_saturates_without_overflow() {
        let limiter = RoomRateLimiter::new(RateLimitConfig {
            max_room_relay_bytes: u64::MAX,
            ..create_test_config()
        });
        let room_id = Uuid::new_v4();

        assert!(limiter
            .check_room_relay_bytes(&room_id, u64::MAX)
            .await
            .is_ok());
        assert!(limiter.check_room_relay_bytes(&room_id, 1).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn room_relay_budget_entries_are_cleaned_up_when_idle() {
        let limiter = RoomRateLimiter::new(RateLimitConfig {
            time_window: Duration::from_millis(50),
            ..create_test_config()
        });
        let room_id = Uuid::new_v4();
        assert!(limiter.check_room_relay_bytes(&room_id, 1).await.is_ok());
        assert!(
            !limiter.room_entries.is_empty(),
            "the charge creates the room's window entry"
        );

        // The cleanup sweep (2x window idle threshold) removes the idle room
        // window so deleted rooms do not leak their entries.
        tokio::time::advance(Duration::from_millis(150)).await;
        limiter.cleanup_old_entries().await;
        assert!(
            limiter.room_entries.is_empty(),
            "idle room windows must be swept"
        );
        assert!(
            limiter.check_room_relay_bytes(&room_id, 1000).await.is_ok(),
            "a swept room starts a fresh full window"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_different_players_independent_limits() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let player1 = Uuid::new_v4();
        let player2 = Uuid::new_v4();

        // Exhaust player1's limit
        assert!(limiter.check_room_creation(&player1).await.is_ok());
        assert!(limiter.check_room_creation(&player1).await.is_ok());
        assert!(limiter.check_room_creation(&player1).await.is_err());

        // Player2 should still be able to create rooms
        assert!(limiter.check_room_creation(&player2).await.is_ok());
        assert!(limiter.check_room_creation(&player2).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_room_creation_counts_as_join_attempt() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let player_id = Uuid::new_v4();

        // Create 2 rooms (which also count as join attempts)
        assert!(limiter.check_room_creation(&player_id).await.is_ok());
        assert!(limiter.check_room_creation(&player_id).await.is_ok());

        // Should have 1 more join attempt available
        assert!(limiter.check_join_attempt(&player_id).await.is_ok());

        // Now join attempts should be exhausted
        assert!(limiter.check_join_attempt(&player_id).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn room_creation_respects_creation_and_join_budgets_atomically() {
        let limiter = RoomRateLimiter::new(RateLimitConfig {
            max_room_creations: 3,
            max_join_attempts: 1,
            ..create_test_config()
        });
        let player_id = Uuid::new_v4();

        assert!(limiter.check_room_creation(&player_id).await.is_ok());
        assert!(matches!(
            limiter.check_room_creation(&player_id).await,
            Err(RateLimitError::JoinLimitExceeded { .. })
        ));

        let stats = limiter
            .get_player_stats(&player_id)
            .await
            .expect("the accepted creation creates one stats entry");
        assert_eq!(
            (stats.room_creations, stats.join_attempts),
            (1, 1),
            "a rejected compound operation must not partially advance either budget"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn room_creation_cannot_overflow_an_exhausted_join_counter() {
        let limiter = RoomRateLimiter::new(RateLimitConfig {
            max_room_creations: u32::MAX,
            max_join_attempts: u32::MAX,
            ..create_test_config()
        });
        let player_id = Uuid::new_v4();
        limiter.entries.insert(
            player_id,
            RateLimitEntry {
                room_creations: 0,
                join_attempts: u32::MAX,
                window_start: Instant::now(),
                ..RateLimitEntry::new()
            },
        );

        assert!(matches!(
            limiter.check_room_creation(&player_id).await,
            Err(RateLimitError::JoinLimitExceeded { .. })
        ));
        let stats = limiter
            .get_player_stats(&player_id)
            .await
            .expect("the preloaded stats entry remains present");
        assert_eq!(
            (stats.room_creations, stats.join_attempts),
            (0, u32::MAX),
            "an exhausted counter must reject instead of wrapping or partially advancing"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn zero_window_does_not_disable_enforcement_for_library_callers() {
        let limiter = RoomRateLimiter::new(RateLimitConfig {
            max_room_creations: 1,
            max_join_attempts: 1,
            time_window: Duration::ZERO,
            ..create_test_config()
        });
        let player_id = Uuid::new_v4();

        assert!(limiter.check_room_creation(&player_id).await.is_ok());
        assert!(matches!(
            limiter.check_room_creation(&player_id).await,
            Err(RateLimitError::RoomCreationLimitExceeded { .. })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_budgets_are_reported_by_actual_source() {
        let metrics = Arc::new(crate::metrics::ServerMetrics::new());
        let player_id = Uuid::new_v4();

        let room_creation = RoomRateLimiter::with_metrics(
            RateLimitConfig {
                max_room_creations: 0,
                ..create_test_config()
            },
            metrics.clone(),
        );
        assert!(room_creation.check_room_creation(&player_id).await.is_err());

        let join_attempt = RoomRateLimiter::with_metrics(
            RateLimitConfig {
                max_room_creations: 1,
                max_join_attempts: 0,
                ..create_test_config()
            },
            metrics.clone(),
        );
        assert!(matches!(
            join_attempt.check_room_creation(&player_id).await,
            Err(RateLimitError::JoinLimitExceeded { .. })
        ));

        let signal = RoomRateLimiter::with_metrics(
            RateLimitConfig {
                max_signals: 0,
                max_signal_errors: 0,
                ..create_test_config()
            },
            metrics.clone(),
        );
        assert!(signal.check_signal(&player_id).await.is_err());
        assert!(signal.check_signal_error(&player_id).await.is_err());

        let snapshot = metrics.snapshot().await.rate_limiting;
        assert_eq!(snapshot.rate_limit_rejections, 4);
        assert_eq!(snapshot.room_creation_rejections, 1);
        assert_eq!(snapshot.join_attempt_rejections, 1);
        assert_eq!(snapshot.signal_rejections, 1);
        assert_eq!(snapshot.signal_error_rejections, 1);
        assert_eq!(snapshot.auth_rejections, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_cleanup_old_entries() {
        let config = RateLimitConfig {
            max_room_creations: 1,
            time_window: Duration::from_millis(50),
            max_join_attempts: 1,
            max_signals: 1,
            max_signal_errors: 1,
            ..create_test_config()
        };
        let limiter = RoomRateLimiter::new(config);
        let player_id = Uuid::new_v4();

        // Create an entry
        let _ = limiter.check_room_creation(&player_id).await;

        // Entry should exist
        assert!(limiter.get_player_stats(&player_id).await.is_some());

        // Wait for cleanup threshold (2x time window)
        tokio::time::advance(Duration::from_millis(150)).await;

        // Run cleanup
        limiter.cleanup_old_entries().await;

        // Entry should be cleaned up
        assert!(limiter.get_player_stats(&player_id).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn cleanup_threshold_saturates_for_maximum_window() {
        let limiter = RoomRateLimiter::new(RateLimitConfig {
            time_window: Duration::MAX,
            ..create_test_config()
        });
        let player_id = Uuid::new_v4();
        assert!(limiter.check_room_creation(&player_id).await.is_ok());

        limiter.cleanup_old_entries().await;

        assert!(limiter.get_player_stats(&player_id).await.is_some());
    }

    #[test]
    fn cleanup_interval_clamps_zero_window_to_nonzero() {
        let config = RateLimitConfig {
            time_window: Duration::ZERO,
            ..create_test_config()
        };
        let limiter = RoomRateLimiter::new(config);
        assert!(
            !limiter.cleanup_interval().is_zero(),
            "a zero rate-limit window must clamp to a non-zero cleanup interval"
        );
    }

    #[test]
    fn cleanup_task_without_runtime_returns_error_instead_of_panicking() {
        let limiter = Arc::new(RoomRateLimiter::new(create_test_config()));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            limiter.start_cleanup_task()
        }));
        assert!(result.is_ok());
        assert!(result.ok().is_some_and(|task| task.is_err()));
    }

    #[tokio::test(start_paused = true)]
    async fn oversized_cleanup_period_survives_a_delayed_first_tick() {
        use std::future::Future;
        let limiter = Arc::new(RoomRateLimiter::new(RateLimitConfig {
            time_window: Duration::MAX,
            ..create_test_config()
        }));
        let player = Uuid::new_v4();
        assert!(limiter.check_room_creation(&player).await.is_ok());
        let cleanup =
            RoomRateLimiter::cleanup_task(Arc::downgrade(&limiter), limiter.cleanup_interval());
        tokio::pin!(cleanup);
        let entries = limiter.hold_player_entries_for_test().await;
        crate::deadline::tests::park_before_first_tick(cleanup.as_mut()).await;
        tokio::time::advance(Duration::from_millis(10)).await;
        std::future::poll_fn(|cx| {
            assert!(cleanup.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(
            Arc::strong_count(&limiter),
            2,
            "first tick must reach the blocked sweep"
        );
        drop(entries);
        std::future::poll_fn(|cx| {
            assert!(cleanup.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(
            Arc::strong_count(&limiter),
            1,
            "completed sweep must release its owner"
        );
        assert!(limiter.get_player_stats(&player).await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn cleanup_task_does_not_keep_limiter_alive() {
        let limiter = Arc::new(RoomRateLimiter::new(RateLimitConfig {
            time_window: Duration::from_secs(1),
            ..create_test_config()
        }));
        let weak = Arc::downgrade(&limiter);
        let handle = Arc::clone(&limiter)
            .start_cleanup_task()
            .expect("runtime exists");
        tokio::task::yield_now().await;
        drop(limiter);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("owner loss must stop cleanup")
            .expect("cleanup must not panic");
        assert!(weak.upgrade().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_player_stats() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let player_id = Uuid::new_v4();

        // Initially no stats
        assert!(limiter.get_player_stats(&player_id).await.is_none());

        // After some activity, stats should be available
        let _ = limiter.check_room_creation(&player_id).await;
        let _ = limiter.check_join_attempt(&player_id).await;
        let _ = limiter.check_signal(&player_id).await;
        let _ = limiter.check_signal_error(&player_id).await;

        let stats = limiter.get_player_stats(&player_id).await.unwrap();
        assert_eq!(stats.room_creations, 1);
        assert_eq!(stats.join_attempts, 2); // Room creation counts as join attempt too
        assert_eq!(stats.signals, 1);
        assert_eq!(stats.signal_errors, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn player_stats_reset_when_the_window_expires() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let player_id = Uuid::new_v4();
        assert!(limiter.check_room_creation(&player_id).await.is_ok());

        tokio::time::advance(Duration::from_millis(101)).await;
        let stats = limiter
            .get_player_stats(&player_id)
            .await
            .expect("the entry remains until cleanup");

        assert_eq!(stats.room_creations, 0);
        assert_eq!(stats.join_attempts, 0);
        assert_eq!(stats.time_until_reset, Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn player_stats_observation_does_not_move_the_enforcement_window() {
        let limiter = RoomRateLimiter::new(RateLimitConfig {
            max_room_creations: 1,
            max_join_attempts: 2,
            ..create_test_config()
        });
        let player_id = Uuid::new_v4();
        assert!(limiter.check_room_creation(&player_id).await.is_ok());

        tokio::time::advance(Duration::from_millis(101)).await;
        assert_eq!(
            limiter
                .get_player_stats(&player_id)
                .await
                .expect("stats entry remains")
                .room_creations,
            0
        );

        tokio::time::advance(Duration::from_millis(49)).await;
        assert!(limiter.check_room_creation(&player_id).await.is_ok());
        tokio::time::advance(Duration::from_millis(52)).await;
        assert!(
            limiter.check_room_creation(&player_id).await.is_err(),
            "the accepted request, not the earlier stats read, must anchor the new window"
        );
    }

    #[test]
    fn signal_error_budget_guidance_is_truthful_about_detail_suppression() {
        // #454: the error budget suppresses only the *detail* of rejection
        // responses. A player whose peers flap burns this budget on routine
        // validation failures, so the guidance must not borrow the
        // valid-signal-budget wording ("Signaling rate limit exceeded") that
        // would tell a healthy client to back off its trickle-ICE.
        let error = RateLimitError::SignalErrorLimitExceeded {
            retry_after: Duration::from_secs(30),
        };
        let text = error.to_string();

        assert!(
            text.contains("rejected signaling messages"),
            "guidance must describe suppression of rejected-signal details, got: {text}"
        );
        assert!(
            text.contains("Valid signals are still relayed"),
            "guidance must state that valid signaling is unaffected, got: {text}"
        );
        assert!(
            text.contains("Try again in 30 seconds"),
            "guidance must keep the retry-after advice, got: {text}"
        );
        assert!(
            !text.contains("Signaling rate limit exceeded"),
            "guidance must not borrow the valid-signal-budget wording, got: {text}"
        );
    }

    #[test]
    fn retry_after_display_rounds_a_live_subsecond_window_up() {
        let error = RateLimitError::JoinLimitExceeded {
            retry_after: Duration::from_millis(1),
        };

        assert_eq!(
            error.to_string(),
            "Join attempt rate limit exceeded. Try again in 1 seconds."
        );
    }

    #[test]
    fn error_reply_gate_charges_exactly_the_budget_per_window() {
        let mut gate = ErrorReplyGate::new(3, Duration::from_secs(60));
        let start = tokio::time::Instant::now();

        assert!(gate.charge(start));
        assert!(gate.charge(start));
        assert!(gate.charge(start));
        assert!(
            !gate.charge(start),
            "the fourth reply in one window must be refused"
        );
    }

    #[test]
    fn error_reply_gate_refuses_everything_when_the_budget_is_zero() {
        let mut gate = ErrorReplyGate::new(0, Duration::from_secs(60));
        let start = tokio::time::Instant::now();

        assert!(
            !gate.charge(start),
            "a zero budget is a total-rejection policy"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn error_reply_gate_reanchors_the_window_after_it_elapses() {
        let mut gate = ErrorReplyGate::new(2, Duration::from_secs(60));
        let start = tokio::time::Instant::now();

        assert!(gate.charge(start));
        assert!(gate.charge(start));
        assert!(!gate.charge(start));

        tokio::time::advance(Duration::from_secs(60)).await;
        let later = tokio::time::Instant::now();
        assert!(
            gate.charge(later),
            "the window must re-anchor once it has elapsed"
        );
        assert!(gate.charge(later));
        assert!(!gate.charge(later));
    }

    #[tokio::test(start_paused = true)]
    async fn error_reply_gate_reports_exhaustion_once_per_window() {
        let mut gate = ErrorReplyGate::new(1, Duration::from_secs(60));
        let start = tokio::time::Instant::now();

        assert!(gate.charge(start));
        assert!(!gate.charge(start));
        assert!(
            gate.report_exhaustion(),
            "the first exhausted observation reports"
        );
        assert!(
            !gate.report_exhaustion(),
            "later withheld replies in the same window must not re-report"
        );

        tokio::time::advance(Duration::from_secs(60)).await;
        let later = tokio::time::Instant::now();
        assert!(gate.charge(later));
        assert!(!gate.charge(later));
        assert!(
            gate.report_exhaustion(),
            "a new exhaustion event after the window roll must report again"
        );
    }

    /// Forensics tallies (issue #526) count every rejection per budget kind
    /// in the player's window, survive repeats, and are consumed — with the
    /// window-summary log decision — by the first enforcement call after the
    /// window rolls over. The stats surface exposes the same tally.
    #[tokio::test(start_paused = true)]
    async fn rejection_tallies_count_per_kind_and_reset_with_the_window() {
        let limiter = RoomRateLimiter::new(RateLimitConfig {
            max_signals: 1,
            max_signal_errors: 1,
            max_join_attempts: 1,
            ..create_test_config()
        });
        let player_id = Uuid::new_v4();

        // Admit one of each kind, then reject one of each.
        assert!(limiter.check_signal(&player_id).await.is_ok());
        assert!(limiter.check_signal_error(&player_id).await.is_ok());
        assert!(limiter.check_join_attempt(&player_id).await.is_ok());
        assert!(limiter.check_signal(&player_id).await.is_err());
        assert!(limiter.check_signal(&player_id).await.is_err());
        assert!(limiter.check_signal_error(&player_id).await.is_err());
        assert!(limiter.check_join_attempt(&player_id).await.is_err());

        let stats = limiter
            .get_player_stats(&player_id)
            .await
            .expect("the enforced player has a stats entry");
        assert_eq!(
            stats.rejections.signals, 2,
            "every signal rejection is tallied, not only the first"
        );
        assert_eq!(stats.rejections.signal_errors, 1);
        assert_eq!(stats.rejections.join_attempts, 1);
        assert_eq!(
            (
                stats.rejections.room_creations,
                stats.rejections.relay_bandwidth
            ),
            (0, 0),
            "untouched budgets stay zero"
        );

        // The window rollover consumes the tally (the caller logs its
        // summary): a post-reset player starts forensics from zero.
        tokio::time::advance(Duration::from_millis(150)).await;
        assert!(limiter.check_signal(&player_id).await.is_ok());
        let stats = limiter
            .get_player_stats(&player_id)
            .await
            .expect("stats entry remains");
        assert!(
            stats.rejections.is_empty(),
            "the rollover must discard the elapsed window's tallies, got {:?}",
            stats.rejections
        );
    }

    /// The room ceiling tallies its own rejections against the room (issue
    /// #526), consumed the same way at the window rollover.
    #[tokio::test(start_paused = true)]
    async fn room_ceiling_rejections_tally_and_reset_with_the_window() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let room_id = Uuid::new_v4();

        assert!(limiter.check_room_relay_bytes(&room_id, 1000).await.is_ok());
        assert!(limiter.check_room_relay_bytes(&room_id, 1).await.is_err());
        assert!(limiter.check_room_relay_bytes(&room_id, 1).await.is_err());
        assert_eq!(
            limiter
                .room_entries
                .get(&room_id)
                .map(|window| window.rejections),
            Some(2),
            "every ceiling rejection is tallied against the room"
        );

        tokio::time::advance(Duration::from_millis(150)).await;
        assert!(
            limiter.check_room_relay_bytes(&room_id, 1000).await.is_ok(),
            "the restored ceiling proves the window rolled over"
        );
        assert_eq!(
            limiter
                .room_entries
                .get(&room_id)
                .map(|window| window.rejections),
            Some(0),
            "the rollover must discard the elapsed window's tally"
        );
    }

    /// Issue #2017: a check locks only its own shard, so a held player
    /// window does not stall another player's relay check. Before #2017 a
    /// window could only be touched through the whole map's write lock, so
    /// every other player's check waited.
    #[tokio::test]
    async fn a_held_player_window_does_not_stall_another_players_relay_check() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let held = Uuid::new_v4();
        let guard = limiter
            .entries
            .entry(held)
            .or_insert_with(RateLimitEntry::new);
        // A player whose shard is free: `try_get` reports a locked shard
        // without blocking.
        let other = loop {
            let candidate = Uuid::new_v4();
            if !limiter.entries.try_get(&candidate).is_locked() {
                break candidate;
            }
        };
        let check = limiter.check_relay_bytes(&other, 100, None);
        tokio::pin!(check);
        assert!(
            matches!(
                futures_util::poll!(&mut check),
                std::task::Poll::Ready(Ok(()))
            ),
            "another player's check must not wait for the held window"
        );
        drop(guard);
    }

    /// Issue #2017: the same for room windows.
    #[tokio::test]
    async fn a_held_room_window_does_not_stall_another_rooms_relay_check() {
        let limiter = RoomRateLimiter::new(create_test_config());
        let held = Uuid::new_v4();
        let guard = limiter
            .room_entries
            .entry(held)
            .or_insert_with(RoomRelayWindow::new);
        let other = loop {
            let candidate = Uuid::new_v4();
            if !limiter.room_entries.try_get(&candidate).is_locked() {
                break candidate;
            }
        };
        let check = limiter.check_room_relay_bytes(&other, 100);
        tokio::pin!(check);
        assert!(
            matches!(
                futures_util::poll!(&mut check),
                std::task::Poll::Ready(Ok(()))
            ),
            "another room's check must not wait for the held window"
        );
        drop(guard);
    }

    /// The summary formatting keeps stable `kind=count` labels and omits
    /// zero kinds, so operators can alert on the log field's shape.
    #[test]
    fn rejection_summary_lists_only_nonzero_budgets_with_stable_labels() {
        let empty = PlayerRejectionStats::default();
        assert!(empty.is_empty());
        assert_eq!(empty.summary(), "", "an empty tally summarizes to nothing");

        let tally = PlayerRejectionStats {
            signals: 12,
            relay_bandwidth: 1,
            ..PlayerRejectionStats::default()
        };
        assert_eq!(tally.summary(), "signal=12, relay_bandwidth=1");
    }
}
