//! In-memory application-ID allowlist for Signal Fish Server.
//!
//! Resolves public application IDs against configuration loaded at startup
//! and replaceable at runtime through [`AppIdAllowlist::reload`] (issue #522:
//! a SIGHUP re-reads the configuration and swaps the set atomically). This
//! module does not authenticate a client or validate a client secret: any
//! client can replay a known app ID. When enforcement is disabled, every app
//! ID receives a default [`AppContext`].
//!
//! A configured per-minute limit is enforced as two sliding windows: the
//! application-wide ceiling and a per-source (IP) share (see
//! [`source_rate_limit`]), so one source that knows a configured app ID cannot
//! continuously exhaust that app's handshake budget and lock out legitimate
//! handshakes (issue #502).

use super::error::AuthError;
use super::rate_limiter::InMemoryRateLimiter;
use crate::config::AppRegistrationEntry;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Per-application rate limit information returned to clients.
///
/// With allowlist enforcement on, `per_minute` is the application-wide
/// handshake ceiling per 60-second window; enforcement additionally bounds
/// each source (IP) to half that budget (at least one — see
/// [`source_rate_limit`]) so one source cannot lock out the app (issue #502).
/// Limits apply only to allowlist entries that configure an explicit
/// `rate_limit_per_minute`; an entry without one advertises the default
/// projections and enforces nothing — omitting the field is the "unlimited"
/// configuration. The `per_hour` and `per_day` fields are advisory
/// projections communicated to clients and are not enforced. Open mode uses
/// fixed legacy values (`1000`, `10000`, `100000`) and enforces none of them.
#[derive(Debug, Clone)]
pub struct RateLimits {
    /// Known-ID handshake attempts allowed per minute — enforced only when
    /// the allowlist entry configures an explicit limit.
    pub per_minute: u32,
    /// Advisory hourly projection; a fixed legacy value in open mode.
    pub per_hour: u32,
    /// Advisory daily projection; a fixed legacy value in open mode.
    pub per_day: u32,
}

/// Application context attached after a public app ID is accepted.
#[derive(Debug, Clone)]
pub struct AppContext {
    pub id: Uuid,
    pub name: String,
    pub organization: Option<String>,
    pub max_rooms: Option<u32>,
    pub max_players_per_room: Option<u8>,
    pub rate_limit_per_minute: Option<u32>,
    /// Optional per-sender relay byte budget override (issue #530); `None`
    /// falls back to the server-wide `rate_limit.max_relay_bytes`.
    pub max_relay_bytes: Option<u64>,
    /// Optional per-app tenant-credential override (issue #574); `None`
    /// falls back to the server-global `security.connect_token.required`.
    /// Open-policy contexts are always `None`: they resolve from a
    /// client-chosen label, so they can only ever inherit the global
    /// default.
    pub require_connect_token: Option<bool>,
    pub rate_limits: RateLimits,
}

/// Default rate limits applied when allowlisting is disabled or an application
/// has no explicit per-minute limit configured.
const DEFAULT_RATE_LIMIT_PER_MINUTE: u32 = 1000;
const DEFAULT_RATE_LIMIT_PER_HOUR: u32 = 10000;
const DEFAULT_RATE_LIMIT_PER_DAY: u32 = 100_000;

/// Maximum accepted app-ID byte length.
///
/// App IDs are attacker-chosen strings that reach operator-facing log lines,
/// error messages, and derived-UUID keys. A generous bound keeps any single
/// handshake from amplifying log volume while leaving room for realistic IDs.
pub const MAX_APP_ID_LENGTH: usize = 256;

/// The per-source (IP) share of an application's configured per-minute
/// handshake budget: half the app ceiling, at least one.
///
/// Splitting the budget this way closes the lockout amplification of issue
/// #502: a single source can spend at most its own share per 60-second
/// window, so one abuser that knows a configured `app_id` can never push the
/// application-wide window to its limit alone — at least half the budget
/// stays reachable to every other source. A botnet spanning many sources is
/// bounded by the application-wide ceiling itself, the same documented way
/// `security.max_connections_per_ip` bounds (but does not eliminate)
/// distributed connection abuse. An application limited to 1 handshake per
/// minute keeps a share of 1: that budget is trivially exhausted by any
/// single admitted handshake, abuser or not.
///
/// Each application window retains one timestamp per admitted resolution and
/// one counter per admitted source. Expiry removes both. Rejected sources
/// retain no counter, so the configured application ceiling bounds this state.
#[must_use]
pub fn source_rate_limit(app_limit: u32) -> u32 {
    (app_limit / 2).max(1)
}

/// Whether an app ID can be accepted and logged safely.
///
/// Rejects control characters (newlines, ANSI escapes, C1 controls) — the
/// classic log-forging vector on `%`-formatted `tracing` fields — and
/// unbounded lengths. Configured allowlist entries are held to the same gate
/// at startup, so a configured ID either resolves exactly as before or the
/// server refuses to start; resolution-time behavior for every accepted
/// configuration is unchanged.
#[must_use]
pub fn app_id_is_log_safe(app_id: &str) -> bool {
    app_id.len() <= MAX_APP_ID_LENGTH && app_id.chars().all(|ch| !ch.is_control())
}

/// Derive a deterministic UUID from a string key using SHA-256. The first 16
/// bytes of the hash are used as the UUID value with the version nibble set
/// to 4 (random) and the variant to RFC 4122.
pub(crate) fn deterministic_uuid(key: &str) -> Uuid {
    let hash = Sha256::digest(key.as_bytes());
    let mut bytes = [0u8; 16];
    let Some(prefix) = hash.get(..16) else {
        tracing::error!("SHA-256 produced an invalid digest length");
        return Uuid::nil();
    };
    bytes.copy_from_slice(prefix);
    // Set version to 4 (bits 48..51)
    if let Some(version) = bytes.get_mut(6) {
        *version = (*version & 0x0F) | 0x40;
    }
    // Set variant to RFC 4122 (bits 64..65)
    if let Some(variant) = bytes.get_mut(8) {
        *variant = (*variant & 0x3F) | 0x80;
    }
    Uuid::from_bytes(bytes)
}

/// Namespace hashed into every open-policy application UUID.
///
/// Configured allowlist applications derive their UUID from the bare app ID.
/// Hashing the open-policy label under this distinct domain keeps the two ID
/// spaces separate (issue #518): an open-mode client cannot land on a
/// configured application's UUID, whether by sending that UUID verbatim or by
/// guessing a colliding label. The separation rests on SHA-256 collision
/// resistance (~2^-128 for a deliberate collision).
const OPEN_POLICY_APP_ID_NAMESPACE: &str = "signal-fish:open-policy-app\0";

/// Derive the open-policy application UUID for a client-supplied `app_id`.
///
/// Deterministic in the label, so the same label always resolves to the same
/// application UUID (stable attribution, stable room membership).
fn open_policy_app_uuid(app_id: &str) -> Uuid {
    deterministic_uuid(&format!("{OPEN_POLICY_APP_ID_NAMESPACE}{app_id}"))
}

/// Outcome of one allowed-apps reload (issue #522).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedAppsReload {
    /// App IDs configured after the reload that were not configured before.
    pub added: Vec<String>,
    /// App IDs configured before the reload that are not configured after.
    pub removed: Vec<String>,
    /// Whether the new set was applied. `false` when allowlist enforcement is
    /// disabled: open mode has no configured set to swap (every label is
    /// accepted), so a reload is a no-op there.
    pub applied: bool,
}

/// In-memory public app-ID allowlist backed by configured application entries.
///
/// The configured set is held behind an atomically swappable snapshot:
/// [`AppIdAllowlist::reload`] builds and validates a replacement map, then
/// swaps it in one step. A resolution that started before the swap keeps
/// running against the old snapshot and a resolution after the swap sees the
/// new one — no resolution observes a half-applied set (issue #522).
pub struct AppIdAllowlist {
    /// Snapshot of the configured applications: public app ID to its shared
    /// accounting and quota context.
    apps: RwLock<Arc<HashMap<String, Arc<AppContext>>>>,
    /// Sliding-window rate limiter holding both the application-wide windows
    /// and the per-(app, source) share windows (see [`source_rate_limit`]).
    rate_limiter: Arc<InMemoryRateLimiter>,
    /// Whether allowlist enforcement is enabled.
    enforce: bool,
    /// Shared server metrics when constructed by `EnhancedGameServer`.
    metrics: Option<Arc<crate::metrics::ServerMetrics>>,
    /// Whether the rate-limiter cleanup task has been started. The task is
    /// idempotent-safe to request repeatedly but must only be spawned once;
    /// a reload can introduce the first rate-limited app after startup.
    cleanup_task_started: AtomicBool,
    #[cfg(test)]
    rate_limit_commit_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl AppIdAllowlist {
    /// Create an enforced allowlist populated from config entries.
    ///
    /// A background rate-limiter cleanup task is started only when at least one
    /// configured application has a `rate_limit_per_minute` set.
    pub fn new(entries: Vec<AppRegistrationEntry>) -> Result<Self, AuthError> {
        Self::new_inner(entries, None)
    }

    pub(crate) fn with_metrics(
        entries: Vec<AppRegistrationEntry>,
        metrics: Arc<crate::metrics::ServerMetrics>,
    ) -> Result<Self, AuthError> {
        Self::new_inner(entries, Some(metrics))
    }

    /// Build the application map from configured entries, rejecting entries
    /// the resolution gate could never accept (log-unsafe IDs, duplicates).
    ///
    /// Returns the map plus whether at least one entry configures an explicit
    /// `rate_limit_per_minute` (the cleanup-task gate). Shared by startup
    /// construction and runtime reload so a reloaded set can never pass a
    /// gate startup would have refused.
    fn app_map_from_entries(
        entries: Vec<AppRegistrationEntry>,
    ) -> Result<(HashMap<String, Arc<AppContext>>, bool), AuthError> {
        let has_rate_limited_app = entries.iter().any(|e| e.rate_limit_per_minute.is_some());

        let mut apps: HashMap<String, Arc<AppContext>> = HashMap::with_capacity(entries.len());
        for (index, entry) in entries.into_iter().enumerate() {
            // Fail fast on entries the resolution gate could never accept:
            // otherwise one misconfigured ID silently fails every handshake
            // for that app with INVALID_APP_ID, indistinguishable from
            // unknown-ID probing. Startup is the only place this can be loud.
            if !app_id_is_log_safe(&entry.app_id) {
                tracing::error!(
                    entry_index = index,
                    app_id_length = entry.app_id.len(),
                    "Configured app ID is not acceptable (control characters or over \
                     MAX_APP_ID_LENGTH bytes); it could never authenticate"
                );
                return Err(AuthError::InvalidAppId);
            }
            let per_minute = entry
                .rate_limit_per_minute
                .unwrap_or(DEFAULT_RATE_LIMIT_PER_MINUTE);
            let info = AppContext {
                // Deterministic UUID derived from the app_id string so that
                // the same config always produces the same UUID.
                id: deterministic_uuid(&entry.app_id),
                name: entry.app_name.clone(),
                organization: None,
                max_rooms: entry.max_rooms,
                max_players_per_room: entry.max_players_per_room,
                rate_limit_per_minute: entry.rate_limit_per_minute,
                max_relay_bytes: entry.max_relay_bytes,
                require_connect_token: entry.require_connect_token,
                rate_limits: RateLimits {
                    per_minute,
                    per_hour: per_minute.saturating_mul(60),
                    per_day: per_minute.saturating_mul(60).saturating_mul(24),
                },
            };
            if apps.insert(entry.app_id, Arc::new(info)).is_some() {
                return Err(AuthError::DuplicateAppId);
            }
        }

        Ok((apps, has_rate_limited_app))
    }

    fn new_inner(
        entries: Vec<AppRegistrationEntry>,
        metrics: Option<Arc<crate::metrics::ServerMetrics>>,
    ) -> Result<Self, AuthError> {
        let (apps, has_rate_limited_app) = Self::app_map_from_entries(entries)?;

        let rate_limiter = Arc::new(InMemoryRateLimiter::new(Duration::from_secs(60)));

        let allowlist = Self {
            apps: RwLock::new(Arc::new(apps)),
            rate_limiter,
            enforce: true,
            metrics,
            cleanup_task_started: AtomicBool::new(false),
            #[cfg(test)]
            rate_limit_commit_hook: None,
        };

        if has_rate_limited_app {
            allowlist.ensure_cleanup_task();
        }

        Ok(allowlist)
    }

    /// Create an open policy that accepts every app ID with default context.
    pub fn disabled() -> Self {
        Self {
            apps: RwLock::new(Arc::new(HashMap::new())),
            rate_limiter: Arc::new(InMemoryRateLimiter::new(Duration::from_secs(60))),
            enforce: false,
            metrics: None,
            cleanup_task_started: AtomicBool::new(false),
            #[cfg(test)]
            rate_limit_commit_hook: None,
        }
    }

    /// Spawn the rate-limiter cleanup task at most once, retrying on a later
    /// reload if construction or a previous reload ran without a Tokio
    /// runtime (the same tolerance as the constructor's warning path).
    fn ensure_cleanup_task(&self) {
        if self
            .cleanup_task_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            if let Err(error) = Arc::clone(&self.rate_limiter).start_cleanup_task() {
                tracing::warn!(%error, "App-ID rate-limit cleanup requires an active Tokio runtime");
                self.cleanup_task_started.store(false, Ordering::Release);
            }
        }
    }

    /// Atomically replace the configured application set (issue #522).
    ///
    /// The replacement is validated with the exact startup gate (log-safety,
    /// duplicate IDs) before the swap, so a rejected reload cannot leave a
    /// partially applied set: the previous set stays active and the error is
    /// returned to the caller for logging. Applications removed by a reload
    /// stop resolving for NEW handshakes immediately; connections that
    /// already resolved a context keep it (revocation of a live connection
    /// remains a restart/tenant-level action, matching the issue contract).
    ///
    /// Open-policy allowlists (enforcement disabled) have no configured set:
    /// the call is a reported no-op.
    pub fn reload(
        &self,
        entries: Vec<AppRegistrationEntry>,
    ) -> Result<AllowedAppsReload, AuthError> {
        if !self.enforce {
            return Ok(AllowedAppsReload {
                added: Vec::new(),
                removed: Vec::new(),
                applied: false,
            });
        }

        let (new_apps, has_rate_limited_app) = Self::app_map_from_entries(entries)?;

        // The diff is computed inside the write-lock critical section so a
        // report can never describe any state but the one this swap
        // publishes (issue #522; the production caller is a serialized
        // SIGHUP loop, this just keeps concurrent callers honest too).
        let mut reload = AllowedAppsReload {
            added: Vec::new(),
            removed: Vec::new(),
            applied: true,
        };
        {
            let mut current = self
                .apps
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            reload.added.extend(
                new_apps
                    .keys()
                    .filter(|app_id| !current.contains_key(*app_id))
                    .cloned(),
            );
            reload.removed.extend(
                current
                    .keys()
                    .filter(|app_id| !new_apps.contains_key(*app_id))
                    .cloned(),
            );
            // Deterministic log ordering regardless of map iteration order.
            reload.added.sort();
            reload.removed.sort();

            // Arm maintenance before publishing the set that needs it.
            if has_rate_limited_app {
                self.ensure_cleanup_task();
            }

            *current = Arc::new(new_apps);
        }

        Ok(reload)
    }

    /// Resolve a public app ID from the connection's source address. This is
    /// the method called by the WebSocket `Authenticate` handshake; the legacy
    /// wire name does not imply proof of client identity.
    ///
    /// When the matched application configures an explicit
    /// `rate_limit_per_minute`, admission charges the per-source (IP) share
    /// and application ceiling atomically. A rejection consumes neither.
    ///
    /// This method is `async` for interface compatibility so that future
    /// implementations (e.g., database-backed auth) can perform I/O without
    /// changing the call-site.
    pub async fn resolve_app_id(
        &self,
        app_id: &str,
        source: IpAddr,
    ) -> Result<AppContext, AuthError> {
        self.resolve_app_id_at(app_id, source, Instant::now()).await
    }

    /// Injected-time variant of [`Self::resolve_app_id`]: the caller supplies
    /// the current monotonic timestamp so window admission is deterministic
    /// (the same convention as
    /// [`InMemoryRateLimiter::check_rate_limit_at`]).
    pub async fn resolve_app_id_at(
        &self,
        app_id: &str,
        source: IpAddr,
        now: Instant,
    ) -> Result<AppContext, AuthError> {
        Ok(self
            .resolve_app_id_at_shared(app_id, source, now)
            .await?
            .to_app_context())
    }

    /// Resolve one connection's application identity without cloning the
    /// configured [`AppContext`] (#636). The returned value is stored compactly
    /// by the connection manager and materializes an owned context only for
    /// the public API.
    pub(crate) async fn resolve_app_id_for_connection(
        &self,
        app_id: &str,
        source: IpAddr,
    ) -> Result<ResolvedAppContext, AuthError> {
        self.resolve_app_id_at_shared(app_id, source, Instant::now())
            .await
    }

    async fn resolve_app_id_at_shared(
        &self,
        app_id: &str,
        source: IpAddr,
        now: Instant,
    ) -> Result<ResolvedAppContext, AuthError> {
        // Vet before any policy path (including the open-policy early return):
        // both modes feed the ID into logs and derived keys, so neither may
        // admit a string that forges log lines or unboundedly bloats them.
        if !app_id_is_log_safe(app_id) {
            return Err(AuthError::InvalidAppId);
        }

        if !self.enforce {
            return Ok(ResolvedAppContext::Default {
                id: open_policy_app_uuid(app_id),
            });
        }

        // Snapshot the configured set: the resolution below runs against one
        // consistent generation even if a reload swaps the map mid-flight
        // (issue #522 atomic-swap contract).
        let apps = Arc::clone(
            &self
                .apps
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        let info = apps.get(app_id).ok_or(AuthError::InvalidAppId)?;

        // Enforce per-app + per-source rate limits if configured.
        if let Some(limit) = info.rate_limit_per_minute {
            self.enforce_rate_limits_at(app_id, source, limit, now)?;
        }

        Ok(ResolvedAppContext::Configured(Arc::clone(info)))
    }

    /// Enforce the configured per-minute budget and source share atomically.
    fn enforce_rate_limits_at(
        &self,
        app_id: &str,
        source: IpAddr,
        limit: u32,
        now: Instant,
    ) -> Result<(), AuthError> {
        let outcome = self
            .rate_limiter
            .check_source_rate_limit_at(app_id, source, limit, source_rate_limit(limit), now)
            .inspect_err(|_| {
                if let Some(metrics) = &self.metrics {
                    metrics.record_rate_limit_rejection(crate::metrics::RateLimitRejection::Auth);
                }
            });
        #[cfg(test)]
        if outcome.is_ok() {
            if let Some(hook) = &self.rate_limit_commit_hook {
                hook();
            }
        }
        outcome
    }
}

fn default_rate_limits() -> RateLimits {
    RateLimits {
        per_minute: DEFAULT_RATE_LIMIT_PER_MINUTE,
        per_hour: DEFAULT_RATE_LIMIT_PER_HOUR,
        per_day: DEFAULT_RATE_LIMIT_PER_DAY,
    }
}

/// Build the default context for use when allowlist enforcement is disabled.
///
/// Open-policy application identity is a client-chosen, unauthenticated label,
/// so the UUID is always derived from the label under an open-policy-only
/// namespace (issue #518): it does not equal a configured application's UUID
/// (derived from the bare app ID), and a client cannot claim another
/// application's identity by sending that application's UUID as its `app_id`.
/// The derivation stays deterministic, so one label keeps one UUID across
/// handshakes and restarts — metrics attribution and same-application room
/// membership remain stable.
///
/// Open-mode application identity scopes room admission (issue #520): rooms are
/// stamped with the creator's application and owned rooms admit only
/// same-application members. The label remains unauthenticated, so this
/// boundary must not be treated as unspoofable: any client can still join a
/// room by sending the same label. Deployment tenancy guarantees require
/// allowlist enforcement (or the credential-auth story of issue #517).
fn open_default_app_context(id: Uuid) -> AppContext {
    AppContext {
        id,
        name: "default".to_string(),
        organization: None,
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute: None,
        // Open-mode identity is a client-chosen label (see below), so it
        // can never carry a per-app relay budget override (issue #530):
        // a spoofable context must not be able to raise or lower the
        // server-wide budget. The same holds for a per-app
        // tenant-credential requirement (issue #574): an open-mode label
        // resolves no registry entry, so it can only inherit the
        // server-global `security.connect_token.required` default.
        max_relay_bytes: None,
        require_connect_token: None,
        rate_limits: default_rate_limits(),
    }
}

/// A resolved application identity for one connection (#636).
///
/// An open-policy default context carries only its derived UUID, while a
/// configured allowlist entry shares the snapshot's [`Arc<AppContext>`]. This
/// avoids reserving the full context inline in every connection record.
#[derive(Debug, Clone)]
pub(crate) enum ResolvedAppContext {
    Default { id: Uuid },
    Configured(Arc<AppContext>),
}

impl ResolvedAppContext {
    pub(crate) fn id(&self) -> Uuid {
        match self {
            Self::Default { id } => *id,
            Self::Configured(context) => context.id,
        }
    }

    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Default { .. } => "default",
            Self::Configured(context) => &context.name,
        }
    }

    pub(crate) fn organization(&self) -> Option<&str> {
        match self {
            Self::Default { .. } => None,
            Self::Configured(context) => context.organization.as_deref(),
        }
    }

    pub(crate) fn rate_limits(&self) -> RateLimits {
        match self {
            Self::Default { .. } => default_rate_limits(),
            Self::Configured(context) => context.rate_limits.clone(),
        }
    }

    pub(crate) fn require_connect_token(&self) -> Option<bool> {
        match self {
            Self::Default { .. } => None,
            Self::Configured(context) => context.require_connect_token,
        }
    }

    pub(crate) fn max_rooms(&self) -> Option<u32> {
        match self {
            Self::Default { .. } => None,
            Self::Configured(context) => context.max_rooms,
        }
    }

    pub(crate) fn max_players_per_room(&self) -> Option<u8> {
        match self {
            Self::Default { .. } => None,
            Self::Configured(context) => context.max_players_per_room,
        }
    }

    pub(crate) fn max_relay_bytes(&self) -> Option<u64> {
        match self {
            Self::Default { .. } => None,
            Self::Configured(context) => context.max_relay_bytes,
        }
    }

    pub(crate) fn configured_context(&self) -> Option<&AppContext> {
        match self {
            Self::Default { .. } => None,
            Self::Configured(context) => Some(context.as_ref()),
        }
    }

    pub(crate) fn to_app_context(&self) -> AppContext {
        match self {
            Self::Default { id } => open_default_app_context(*id),
            Self::Configured(context) => context.as_ref().clone(),
        }
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "middleware_tests.rs"]
mod tests;
