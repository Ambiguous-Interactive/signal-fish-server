use std::collections::{HashMap, VecDeque};
#[cfg(all(test, signal_fish_repository_tests))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use anyhow::Result;
use serde::Serialize;
use tokio::sync::{watch, RwLock};
use tokio::time::Duration;

use crate::config::DashboardHistoryField;
use crate::database::GameDatabase;

use super::signed_duration_from_std;

#[derive(Debug, Clone)]
pub struct DashboardMetricsView {
    pub rooms_by_game: HashMap<String, usize>,
    pub player_percentiles: HashMap<String, f64>,
    pub game_percentiles: HashMap<String, HashMap<String, f64>>,
    pub active_rooms: usize,
    pub fetched_at: Option<jiff::Timestamp>,
    pub stale: bool,
    pub last_error: Option<String>,
    pub refresh_interval_secs: u64,
    pub history: Vec<DashboardHistoryEntry>,
}

#[derive(Debug)]
pub(super) struct DashboardMetricsCache {
    inner: RwLock<DashboardMetricsCacheState>,
    refresh_interval: Duration,
    refresh_interval_secs: u64,
    stale_after: jiff::SignedDuration,
    metrics: Arc<crate::metrics::ServerMetrics>,
    history_fields: HistoryFields,
    shutdown_tx: watch::Sender<bool>,
    #[cfg(all(test, signal_fish_repository_tests))]
    refresh_gate: Arc<RefreshGate>,
}

#[cfg(all(test, signal_fish_repository_tests))]
#[derive(Debug, Default)]
struct RefreshGate {
    pause_next: AtomicBool,
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(all(test, signal_fish_repository_tests))]
impl RefreshGate {
    async fn wait_if_paused(&self) {
        if self.pause_next.swap(false, Ordering::AcqRel) {
            self.started.notify_one();
            self.release.notified().await;
        }
    }
}

#[derive(Debug)]
struct DashboardMetricsCacheState {
    snapshot: Option<DashboardMetricsSnapshot>,
    last_error: Option<String>,
    history: VecDeque<DashboardHistoryEntry>,
    history_capacity: usize,
}

impl DashboardMetricsCacheState {
    /// Reserve a bounded history with at least one retained sample.
    fn new(history_capacity: usize) -> Self {
        let history_capacity = history_capacity.max(1);
        Self {
            snapshot: None,
            last_error: None,
            history: VecDeque::with_capacity(history_capacity),
            history_capacity,
        }
    }

    /// Retain selected fields in oldest-to-newest order without shifting prior samples.
    fn push_history(&mut self, snapshot: &DashboardMetricsSnapshot, fields: &HistoryFields) {
        let entry = DashboardHistoryEntry::from_snapshot(snapshot, fields);
        if self.history.len() == self.history_capacity {
            self.history.pop_front();
        }
        self.history.push_back(entry);
    }
}

#[derive(Debug, Clone)]
struct DashboardMetricsSnapshot {
    rooms_by_game: HashMap<String, usize>,
    player_percentiles: HashMap<String, f64>,
    game_percentiles: HashMap<String, HashMap<String, f64>>,
    active_rooms: usize,
    /// Sampled from the server-wide connection gauge when the snapshot publishes.
    active_connections: u64,
    /// Sampled from the server-wide cumulative room-creation counter when the
    /// snapshot publishes.
    rooms_created: u64,
    /// Wall clock (durable record): the absolute sample stamp surfaced in the
    /// dashboard payload, history, and the prometheus last-refresh gauge.
    fetched_at: jiff::Timestamp,
    /// Monotonic capture instant: the only input to the staleness decision,
    /// so a wall-clock step cannot flag a fresh cache stale or keep a dead
    /// one fresh. Deterministic under paused tokio time.
    fetched_at_instant: tokio::time::Instant,
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardHistoryEntry {
    #[serde(serialize_with = "crate::wall_time::serialize_timestamp")]
    pub fetched_at: jiff::Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_rooms: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_connections: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rooms_created: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rooms_by_game: Option<HashMap<String, usize>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub player_percentiles: Option<HashMap<String, f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_percentiles: Option<HashMap<String, HashMap<String, f64>>>,
}

impl DashboardHistoryEntry {
    fn from_snapshot(snapshot: &DashboardMetricsSnapshot, fields: &HistoryFields) -> Self {
        Self {
            fetched_at: snapshot.fetched_at,
            active_rooms: fields.active_rooms.then_some(snapshot.active_rooms),
            active_connections: fields
                .active_connections
                .then_some(snapshot.active_connections),
            rooms_created: fields.rooms_created.then_some(snapshot.rooms_created),
            rooms_by_game: fields.rooms_by_game.then(|| snapshot.rooms_by_game.clone()),
            player_percentiles: fields
                .player_percentiles
                .then(|| snapshot.player_percentiles.clone()),
            game_percentiles: fields
                .game_percentiles
                .then(|| snapshot.game_percentiles.clone()),
        }
    }
}

const DASHBOARD_CACHE_HISTORY_MAX_CAPACITY: usize =
    crate::config::defaults::DASHBOARD_CACHE_HISTORY_MAX_SAMPLES;

impl DashboardMetricsCache {
    pub(super) fn new(
        refresh_interval: Duration,
        stale_after: Duration,
        metrics: Arc<crate::metrics::ServerMetrics>,
        history_capacity: usize,
        history_fields: &[DashboardHistoryField],
    ) -> Self {
        let safe_refresh = refresh_interval.max(Duration::from_secs(1));
        let safe_stale = stale_after.max(safe_refresh);
        let history_fields = HistoryFields::from_fields(history_fields);
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            inner: RwLock::new(DashboardMetricsCacheState::new(history_capacity)),
            refresh_interval: safe_refresh,
            refresh_interval_secs: safe_refresh.as_secs().max(1),
            stale_after: signed_duration_from_std(safe_stale),
            metrics,
            history_fields,
            shutdown_tx,
            #[cfg(all(test, signal_fish_repository_tests))]
            refresh_gate: Arc::new(RefreshGate::default()),
        }
    }

    pub(super) fn history_capacity_for_window(
        refresh_interval: Duration,
        history_window_secs: u64,
    ) -> usize {
        let interval_secs = refresh_interval.as_secs().max(1);
        let window_secs = history_window_secs.max(interval_secs);
        let samples = window_secs.div_ceil(interval_secs);
        let bounded =
            samples.min(u64::try_from(DASHBOARD_CACHE_HISTORY_MAX_CAPACITY).unwrap_or(u64::MAX));
        usize::try_from(bounded)
            .unwrap_or(DASHBOARD_CACHE_HISTORY_MAX_CAPACITY)
            .max(1)
    }

    /// Spawn a refresh loop bounded by the cache and database owners.
    ///
    /// Each database read races the retained cache-shutdown signal without
    /// holding a strong cache reference. A completed sample upgrades the cache
    /// only long enough to publish it, and both owners are released before the
    /// task sleeps. Dropping the cache therefore cancels an in-flight read or
    /// wakes the sleeping task instead of retaining resources until the next
    /// configured refresh.
    pub(super) fn spawn(
        self: &Arc<Self>,
        database: Arc<dyn GameDatabase>,
    ) -> tokio::task::JoinHandle<()> {
        let cache = Arc::downgrade(self);
        let database = Arc::downgrade(&database);
        let mut shutdown = self.shutdown_tx.subscribe();
        #[cfg(all(test, signal_fish_repository_tests))]
        let refresh_gate = Arc::clone(&self.refresh_gate);
        tokio::spawn(async move {
            loop {
                if *shutdown.borrow() {
                    break;
                }
                let Some(database) = database.upgrade() else {
                    break;
                };
                let snapshot = tokio::select! {
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                        continue;
                    }
                    snapshot = async {
                        #[cfg(all(test, signal_fish_repository_tests))]
                        refresh_gate.wait_if_paused().await;
                        Self::fetch_snapshot(database).await
                    } => snapshot,
                };

                let Some(cache) = cache.upgrade() else {
                    break;
                };
                cache.record_refresh_result(snapshot).await;
                let refresh_interval = cache.refresh_interval;
                drop(cache);

                tokio::select! {
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                    () = tokio::time::sleep(refresh_interval) => {}
                }
            }
        })
    }

    async fn record_refresh_result(&self, result: Result<DashboardMetricsSnapshot>) {
        match result {
            Ok(mut snapshot) => {
                // Connection and room-creation history comes from the live
                // server-wide counters; stamp them when the storage snapshot
                // publishes so every sample carries that refresh's values.
                snapshot.active_connections =
                    self.metrics.active_connections.load(Ordering::Relaxed);
                snapshot.rooms_created = self.metrics.rooms_created.load(Ordering::Relaxed);
                let fetched_at = snapshot.fetched_at;
                {
                    let mut guard = self.inner.write().await;
                    guard.push_history(&snapshot, &self.history_fields);
                    guard.snapshot = Some(snapshot);
                    guard.last_error = None;
                }
                self.metrics.set_dashboard_cache_last_refresh(fetched_at);
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to refresh dashboard metrics cache");
                {
                    let mut guard = self.inner.write().await;
                    guard.last_error = Some(err.to_string());
                }
                self.metrics.increment_dashboard_cache_refresh_failures();
            }
        }
    }

    /// Fetch one dashboard sample through the backend's snapshot query.
    async fn fetch_snapshot(database: Arc<dyn GameDatabase>) -> Result<DashboardMetricsSnapshot> {
        let crate::database::RoomMetricsSnapshot {
            rooms_by_game,
            player_percentiles,
            game_percentiles,
        } = database.get_room_metrics_snapshot().await?;
        let active_rooms = rooms_by_game.values().sum();

        Ok(DashboardMetricsSnapshot {
            rooms_by_game,
            player_percentiles,
            game_percentiles,
            active_rooms,
            active_connections: 0,
            rooms_created: 0,
            // Wall clock (durable record): absolute sample stamp; the
            // staleness decision reads `fetched_at_instant` instead.
            fetched_at: jiff::Timestamp::now(),
            fetched_at_instant: tokio::time::Instant::now(),
        })
    }

    /// Copy the last sample and ordered history with monotonic staleness.
    pub(super) async fn view(&self) -> DashboardMetricsView {
        let guard = self.inner.read().await;
        let (rooms_by_game, player_percentiles, game_percentiles, active_rooms, fetched_at) =
            if let Some(snapshot) = &guard.snapshot {
                (
                    snapshot.rooms_by_game.clone(),
                    snapshot.player_percentiles.clone(),
                    snapshot.game_percentiles.clone(),
                    snapshot.active_rooms,
                    Some(snapshot.fetched_at),
                )
            } else {
                (HashMap::new(), HashMap::new(), HashMap::new(), 0, None)
            };

        let history = guard.history.iter().cloned().collect();

        // Staleness is a monotonic elapsed decision (see the snapshot's
        // `fetched_at_instant`); the wall stamp is surfaced but never decides.
        let stale = match &guard.snapshot {
            Some(snapshot) => {
                let elapsed = snapshot.fetched_at_instant.elapsed();
                jiff::SignedDuration::try_from(elapsed).unwrap_or(jiff::SignedDuration::MAX)
                    > self.stale_after
            }
            None => true,
        };

        DashboardMetricsView {
            rooms_by_game,
            player_percentiles,
            game_percentiles,
            active_rooms,
            fetched_at,
            stale,
            last_error: guard.last_error.clone(),
            refresh_interval_secs: self.refresh_interval_secs,
            history,
        }
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    fn pause_next_refresh_for_test(&self) {
        self.refresh_gate.pause_next.store(true, Ordering::Release);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    async fn wait_for_paused_refresh_for_test(&self) {
        self.refresh_gate.started.notified().await;
    }
}

impl Drop for DashboardMetricsCache {
    fn drop(&mut self) {
        self.shutdown_tx.send_replace(true);
    }
}

#[derive(Debug, Clone)]
struct HistoryFields {
    active_rooms: bool,
    active_connections: bool,
    rooms_created: bool,
    rooms_by_game: bool,
    player_percentiles: bool,
    game_percentiles: bool,
}

impl HistoryFields {
    fn from_fields(fields: &[DashboardHistoryField]) -> Self {
        let mut settings = Self {
            active_rooms: false,
            active_connections: false,
            rooms_created: false,
            rooms_by_game: false,
            player_percentiles: false,
            game_percentiles: false,
        };

        for field in fields {
            match field {
                DashboardHistoryField::ActiveRooms => settings.active_rooms = true,
                DashboardHistoryField::ActiveConnections => settings.active_connections = true,
                DashboardHistoryField::RoomsCreated => settings.rooms_created = true,
                DashboardHistoryField::RoomsByGame => settings.rooms_by_game = true,
                DashboardHistoryField::PlayerPercentiles => {
                    settings.player_percentiles = true;
                }
                DashboardHistoryField::GamePercentiles => settings.game_percentiles = true,
            }
        }

        if !(settings.active_rooms
            || settings.active_connections
            || settings.rooms_created
            || settings.rooms_by_game
            || settings.player_percentiles
            || settings.game_percentiles)
        {
            settings.active_rooms = true;
        }

        settings
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "dashboard_cache_tests.rs"]
mod publication_tests;
