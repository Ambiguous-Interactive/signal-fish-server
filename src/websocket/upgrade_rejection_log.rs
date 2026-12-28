//! Per-source throttled warnings for rejected WebSocket upgrades.
//!
//! The upgrade endpoint is unauthenticated, so one `warn!` per rejection would
//! let an anonymous request loop grow the log indefinitely — the same
//! log-disk amplification class the metrics endpoints closed in #410. Unlike
//! metric rejections, an upgrade rejection carries per-source forensics, and
//! collapsing by outcome alone would merge distinct attackers into one line.
//! Warnings are therefore throttled per `(peer, outcome)` window: the first
//! occurrence is emitted verbatim, in-window repeats are counted silently,
//! and the next emission after the quiet period summarizes them. This
//! conservation holds only modulo eviction: when the bounded map evicts a
//! still-live window (only reachable under a source-churn flood), its
//! silently counted repeats are discarded and the source restarts with a
//! fresh first emission. That is the intended trade — log volume stays
//! bounded ahead of forensic completeness.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Minimum quiet period between emitted WebSocket-upgrade-rejection warnings
/// for one source.
///
/// Sixty seconds matches the metrics-rejection throttle: it keeps the first
/// signal and a periodic suppressed-count summary at negligible volume while
/// an attacker gains nothing from request volume.
const UPGRADE_REJECTION_LOG_MIN_INTERVAL: Duration = Duration::from_secs(60);

/// Maximum simultaneously tracked `(peer, outcome)` windows.
///
/// The map must stay bounded because rotating real source addresses across a
/// botnet or NAT pool is a cheaper attack than the log volume it would
/// otherwise cause. 4096 windows
/// cover legitimate deployment scales (NAT gateways plus distinct outcomes)
/// at a few hundred kilobytes; eviction prefers windows that already elapsed
/// their quiet period, then the least recently useful live window.
const UPGRADE_REJECTION_LOG_MAX_TRACKED_SOURCES: usize = 4096;

/// One decision to emit an upgrade-rejection warning for a source.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UpgradeRejectionLogEmission {
    /// The first rejection for this source after a quiet period (or ever).
    First,
    /// A quiet-period boundary reached while earlier rejections were
    /// suppressed; the count summarizes them.
    WithSuppressedCount { suppressed: u64 },
}

#[derive(Default)]
struct SourceWindows {
    /// Last emission instant plus suppressed-rejection count per source.
    windows: HashMap<(IpAddr, &'static str), (Instant, u64)>,
}

impl SourceWindows {
    fn within_quiet_period(last_emission: Instant, now: Instant) -> bool {
        now.saturating_duration_since(last_emission) < UPGRADE_REJECTION_LOG_MIN_INTERVAL
    }

    /// Drop windows whose quiet period already elapsed, then — if still at
    /// capacity — evict the live window with the oldest last emission,
    /// tie-broken by source key so exactly one loser always results.
    fn make_room(&mut self, now: Instant) {
        if self.windows.len() < UPGRADE_REJECTION_LOG_MAX_TRACKED_SOURCES {
            return;
        }
        self.windows
            .retain(|_, (last_emission, _)| Self::within_quiet_period(*last_emission, now));
        if self.windows.len() >= UPGRADE_REJECTION_LOG_MAX_TRACKED_SOURCES {
            // Tie-break equal emissions by source key so eviction is
            // deterministic regardless of hash-map iteration order.
            let oldest = self
                .windows
                .iter()
                .min_by_key(|(key, (last_emission, _))| (*last_emission, *key))
                .map(|(key, _)| *key);
            if let Some(key) = oldest {
                self.windows.remove(&key);
            }
        }
    }

    fn record_at(
        &mut self,
        source: (IpAddr, &'static str),
        now: Instant,
    ) -> Option<UpgradeRejectionLogEmission> {
        if let Some((last_emission, suppressed)) = self.windows.get_mut(&source) {
            if Self::within_quiet_period(*last_emission, now) {
                // A u64 counter cannot saturate from log throttling alone.
                *suppressed = suppressed.saturating_add(1);
                return None;
            }
            let emission = UpgradeRejectionLogEmission::WithSuppressedCount {
                suppressed: *suppressed,
            };
            *last_emission = now;
            *suppressed = 0;
            return Some(emission);
        }
        self.make_room(now);
        self.windows.insert(source, (now, 0));
        Some(UpgradeRejectionLogEmission::First)
    }
}

/// Emits at most one rejected-upgrade warning per source quiet period,
/// counting suppressed repeats so the next emission carries their number.
///
/// The decision logic is pure (tests drive it with synthetic instants); the
/// handler maps a returned [`UpgradeRejectionLogEmission`] to the actual
/// `tracing::warn!` with the triggering request's correlation fields.
#[derive(Default)]
pub(crate) struct UpgradeRejectionLogThrottle {
    state: Mutex<SourceWindows>,
}

impl UpgradeRejectionLogThrottle {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Record one rejected upgrade from `peer_ip` with `outcome` at `now`.
    ///
    /// Returns the emission to log, or `None` when the rejection falls inside
    /// the source's quiet period following a previous emission.
    fn record_at(
        &self,
        peer_ip: IpAddr,
        outcome: &'static str,
        now: Instant,
    ) -> Option<UpgradeRejectionLogEmission> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.record_at((peer_ip, outcome), now)
    }

    /// Production entry point: decide and emit the warning in one step.
    ///
    /// The first emission keeps the exact field set of the historical
    /// per-request warning; boundary summaries add only `suppressed_repeats`.
    pub(crate) fn record(
        &self,
        peer_ip: IpAddr,
        outcome: &'static str,
        request_id: &str,
        probe_attempt_id: Option<&str>,
        http_status: u16,
    ) {
        match self.record_at(peer_ip, outcome, Instant::now()) {
            Some(UpgradeRejectionLogEmission::First) => {
                tracing::warn!(
                    request_id,
                    probe_attempt_id,
                    peer_ip = %peer_ip,
                    outcome,
                    http_status,
                    "WebSocket upgrade rejected"
                );
            }
            Some(UpgradeRejectionLogEmission::WithSuppressedCount { suppressed }) => {
                tracing::warn!(
                    request_id,
                    probe_attempt_id,
                    peer_ip = %peer_ip,
                    outcome,
                    http_status,
                    suppressed_repeats = suppressed,
                    "WebSocket upgrade rejections (throttled)"
                );
            }
            None => {}
        }
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "upgrade_rejection_log_tests.rs"]
mod tests;
