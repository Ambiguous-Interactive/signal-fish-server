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
    #[cfg(all(test, signal_fish_repository_tests))]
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

/// Shared fixed-window limits for a connection's error-reply gates (#636).
#[derive(Debug)]
pub(crate) struct ErrorReplyBudget {
    limit: u32,
    window: Duration,
}

impl ErrorReplyBudget {
    pub(crate) fn new(limit: u32, window: Duration) -> Self {
        Self { limit, window }
    }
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
    budget: Arc<ErrorReplyBudget>,
    window_start: Instant,
    charged: u32,
    exhaustion_reported: bool,
}

impl ErrorReplyGate {
    pub fn new(limit: u32, window: Duration) -> Self {
        Self::from_budget(Arc::new(ErrorReplyBudget::new(limit, window)))
    }

    pub(crate) fn from_budget(budget: Arc<ErrorReplyBudget>) -> Self {
        Self {
            budget,
            window_start: Instant::now(),
            charged: 0,
            exhaustion_reported: false,
        }
    }

    /// Charge one polite error reply. `false` means the fixed window is
    /// exhausted and the connection must close instead of replying.
    pub fn charge(&mut self, now: Instant) -> bool {
        if self.budget.limit == 0 {
            return false;
        }
        if now.duration_since(self.window_start) >= self.budget.window {
            self.window_start = now;
            self.charged = 0;
            self.exhaustion_reported = false;
        }
        if self.charged >= self.budget.limit {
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

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "rate_limit_tests.rs"]
mod tests;
