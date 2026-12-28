//! In-memory per-application rate limiter using a sliding-window counter.

use super::error::AuthError;
use dashmap::DashMap;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default)]
struct RateWindow {
    timestamps: VecDeque<(Instant, Option<IpAddr>)>,
    sources: HashMap<IpAddr, usize>,
}

impl RateWindow {
    fn trim(&mut self, now: Instant, duration: Duration) {
        while self
            .timestamps
            .front()
            .is_some_and(|(stamp, _)| now.duration_since(*stamp) >= duration)
        {
            if let Some((_, Some(source))) = self.timestamps.pop_front() {
                if let Some(count) = self.sources.get_mut(&source) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        self.sources.remove(&source);
                    }
                }
            }
        }
    }

    fn record(&mut self, now: Instant, source: Option<IpAddr>) {
        /* Concurrent callers can sample the clock before acquiring this entry. */
        if self
            .timestamps
            .back()
            .is_some_and(|(stamp, _)| *stamp > now)
        {
            let index = self
                .timestamps
                .binary_search_by_key(&now, |(stamp, _)| *stamp)
                .unwrap_or_else(|index| index);
            self.timestamps.insert(index, (now, source));
        } else {
            self.timestamps.push_back((now, source));
        }
        if let Some(source) = source {
            let count = self.sources.entry(source).or_default();
            *count = count.saturating_add(1);
        }
    }
}

/// Sliding-window rate limiter backed by `DashMap`.
///
/// Each application ID maps to one locked window that records the
/// timestamps of recent requests. When `check_rate_limit` is called the
/// window is trimmed to the last 60 seconds before comparing the count
/// against the configured limit.
///
/// The monotonic clock is read only inside the thin [`Self::check_rate_limit`]
/// and `cleanup` wrappers; the `*_at` variants take an explicit
/// timestamp so time-driven behavior is testable deterministically (see
/// `.llm/context-testing.md`, "Injectable time").
pub struct InMemoryRateLimiter {
    windows: DashMap<String, RateWindow>,
    cleanup_interval: Duration,
    window_duration: Duration,
}

impl InMemoryRateLimiter {
    /// Create a new rate limiter with the given cleanup interval.
    pub fn new(cleanup_interval: Duration) -> Self {
        Self {
            windows: DashMap::new(),
            cleanup_interval,
            window_duration: Duration::from_secs(60),
        }
    }

    /// Check whether `app_id` has exceeded `limit_per_minute` requests in the
    /// last 60 seconds. If the request is allowed, the current timestamp is
    /// recorded and `Ok(())` is returned. Otherwise
    /// `Err(AuthError::RateLimitExceeded)` is returned.
    pub fn check_rate_limit(&self, app_id: &str, limit_per_minute: u32) -> Result<(), AuthError> {
        self.check_rate_limit_at(app_id, limit_per_minute, Instant::now())
    }

    /// Injected-time variant of [`Self::check_rate_limit`]: the caller supplies
    /// the current monotonic timestamp so window expiry is deterministic.
    ///
    /// A recorded timestamp stops counting against the limit once
    /// `now - recorded >= window_duration` (the boundary is inclusive: a
    /// request at exactly `recorded + window_duration` no longer observes it).
    pub fn check_rate_limit_at(
        &self,
        app_id: &str,
        limit_per_minute: u32,
        now: Instant,
    ) -> Result<(), AuthError> {
        self.check_windows_at(app_id, limit_per_minute, None, now)
    }

    /// Check and charge the application ceiling and its source share together.
    /// A rejection records no timestamp in either dimension.
    pub(crate) fn check_source_rate_limit_at(
        &self,
        app_id: &str,
        source: IpAddr,
        app_limit: u32,
        source_limit: u32,
        now: Instant,
    ) -> Result<(), AuthError> {
        self.check_windows_at(app_id, app_limit, Some((source, source_limit)), now)
    }

    fn check_windows_at(
        &self,
        app_id: &str,
        app_limit: u32,
        source_limit: Option<(IpAddr, u32)>,
        now: Instant,
    ) -> Result<(), AuthError> {
        let mut entry = self.windows.entry(app_id.to_owned()).or_default();
        let window = entry.value_mut();
        window.trim(now, self.window_duration);
        if window.timestamps.len() >= app_limit as usize
            || source_limit.is_some_and(|(source, limit)| {
                window.sources.get(&source).copied().unwrap_or(0) >= limit as usize
            })
        {
            return Err(AuthError::RateLimitExceeded);
        }
        window.record(now, source_limit.map(|(source, _)| source));
        Ok(())
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn window_len(&self, key: &str) -> usize {
        self.windows
            .get(key)
            .map(|entry| entry.timestamps.len())
            .unwrap_or(0)
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn source_window_len(&self, app_id: &str, source: IpAddr) -> usize {
        self.windows
            .get(app_id)
            .and_then(|entry| entry.sources.get(&source).copied())
            .unwrap_or(0)
    }

    /// Spawn a background task that periodically removes stale entries from
    /// the rate-limit map so memory usage stays bounded.
    ///
    /// Returns the `JoinHandle` so callers can abort the task during shutdown.
    pub fn start_cleanup_task(
        self: Arc<Self>,
    ) -> Result<tokio::task::JoinHandle<()>, tokio::runtime::TryCurrentError> {
        /* Public embedders retain the one-second minimum cleanup cadence. */
        let interval = self.cleanup_interval.max(Duration::from_secs(1));
        let limiter = Arc::downgrade(&self);
        let runtime = tokio::runtime::Handle::try_current()?;
        Ok(runtime.spawn(Self::cleanup_task(limiter, interval)))
    }

    async fn cleanup_task(limiter: std::sync::Weak<Self>, interval: Duration) {
        let mut tick = crate::deadline::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Some(limiter) = limiter.upgrade() else {
                break;
            };
            limiter.cleanup();
        }
    }

    /// Remove entries whose sliding windows are completely empty (all
    /// timestamps have expired).
    pub(crate) fn cleanup(&self) {
        self.cleanup_at(Instant::now())
    }

    /// Injected-time variant of [`Self::cleanup`].
    pub(crate) fn cleanup_at(&self, now: Instant) {
        let window = self.window_duration;

        self.windows.retain(|_key, entry| {
            entry.trim(now, window);
            !entry.timestamps.is_empty()
        });
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "rate_limiter_tests.rs"]
mod tests;
