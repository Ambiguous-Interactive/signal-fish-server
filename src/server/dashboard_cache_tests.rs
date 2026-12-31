use super::*;
use crate::database::InMemoryDatabase;
use std::collections::BTreeSet;

fn sample(rooms: usize) -> DashboardMetricsSnapshot {
    DashboardMetricsSnapshot {
        rooms_by_game: HashMap::from([("game".to_string(), rooms)]),
        player_percentiles: HashMap::from([("p50".to_string(), 2.0)]),
        game_percentiles: HashMap::from([(
            "game".to_string(),
            HashMap::from([("p95".to_string(), 4.0)]),
        )]),
        active_rooms: rooms,
        active_connections: 0,
        rooms_created: 0,
        fetched_at: jiff::Timestamp::new(i64::try_from(rooms).unwrap(), 0).unwrap(),
        fetched_at_instant: tokio::time::Instant::now(),
    }
}

/// Reject separate-query cache routing through a deterministic room deletion.
#[tokio::test]
async fn cache_snapshot_uses_consistent_storage_during_room_deletion() {
    use crate::database::{GameDatabase, InMemoryDatabase};
    let database = Arc::new(InMemoryDatabase::new());
    let room = database
        .create_room(
            "cache-sample".into(),
            Some("CACHE1".into()),
            4,
            true,
            crate::protocol::PlayerId::from_u128(1),
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    database.pause_next_room_metrics_for_test();
    let mut collection = Box::pin(DashboardMetricsCache::fetch_snapshot(database.clone()));
    assert!(futures_util::poll!(&mut collection).is_pending());
    database.delete_room(&room.id).await.unwrap();
    database.release_paused_room_metrics_for_test();
    let snapshot = collection.await.unwrap();
    assert_eq!(snapshot.active_rooms, 0);
    assert!(snapshot.rooms_by_game.is_empty());
    assert!(snapshot.player_percentiles.is_empty());
    assert!(snapshot.game_percentiles.is_empty());
}

/// Preserve selected fields, FIFO history and the last successful sample across errors.
#[tokio::test(start_paused = true)]
async fn refresh_keeps_selected_history_and_last_success_after_error() {
    for capacity in [0, 1, 4] {
        for full_history in [false, true] {
            let fields = if full_history {
                vec![
                    DashboardHistoryField::ActiveRooms,
                    DashboardHistoryField::RoomsByGame,
                    DashboardHistoryField::PlayerPercentiles,
                    DashboardHistoryField::GamePercentiles,
                ]
            } else {
                vec![DashboardHistoryField::ActiveRooms]
            };
            let cache = DashboardMetricsCache::new(
                Duration::from_secs(5),
                Duration::from_secs(10),
                Arc::new(crate::metrics::ServerMetrics::new()),
                capacity,
                &fields,
            );
            let retained = capacity.max(1);
            for rooms in 1..=8 {
                cache.record_refresh_result(Ok(sample(rooms))).await;
                let view = cache.view().await;
                assert_eq!(view.active_rooms, rooms);
                assert_eq!(view.rooms_by_game["game"], rooms);
                assert_eq!(view.player_percentiles["p50"], 2.0);
                assert_eq!(view.game_percentiles["game"]["p95"], 4.0);
                assert_eq!(view.history.len(), rooms.min(retained));
                for (index, entry) in view.history.iter().enumerate() {
                    assert_eq!(
                        entry.active_rooms,
                        Some(rooms - view.history.len() + index + 1)
                    );
                    assert_eq!(entry.rooms_by_game.is_some(), full_history);
                    assert_eq!(entry.player_percentiles.is_some(), full_history);
                    assert_eq!(entry.game_percentiles.is_some(), full_history);
                    if full_history {
                        assert_eq!(
                            entry.rooms_by_game.as_ref().unwrap()["game"],
                            entry.active_rooms.unwrap()
                        );
                        assert_eq!(entry.game_percentiles.as_ref().unwrap()["game"]["p95"], 4.0);
                    }
                }
                assert!(!view.stale);
                assert!(view.last_error.is_none());
                assert!(
                    cache.inner.read().await.history.capacity() <= retained,
                    "history must not grow beyond {retained} samples"
                );
            }
            let before = cache.view().await;
            cache
                .record_refresh_result(Err(anyhow::anyhow!("storage unavailable")))
                .await;
            tokio::time::advance(Duration::from_secs(11)).await;
            let failed = cache.view().await;
            assert_eq!(failed.fetched_at, before.fetched_at);
            assert_eq!(failed.active_rooms, before.active_rooms);
            assert_eq!(
                serde_json::to_value(&failed.history).unwrap(),
                serde_json::to_value(&before.history).unwrap()
            );
            assert_eq!(failed.last_error.as_deref(), Some("storage unavailable"));
            assert!(failed.stale);
            cache.record_refresh_result(Ok(sample(9))).await;
            let recovered = cache.view().await;
            assert_eq!(recovered.active_rooms, 9);
            assert!(recovered.last_error.is_none());
            assert!(!recovered.stale);
            assert_eq!(recovered.history.len(), retained);
            assert_eq!(recovered.history.last().unwrap().active_rooms, Some(9));
        }
    }
}

/// Selecting the connection and room-creation history fields records their
/// metrics values instead of silently falling back to `active_rooms`.
#[tokio::test(start_paused = true)]
async fn selected_connection_and_room_history_fields_are_recorded() {
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    metrics.increment_connections();
    metrics.increment_rooms_created();
    let cache = DashboardMetricsCache::new(
        Duration::from_secs(5),
        Duration::from_secs(10),
        metrics,
        4,
        &[
            DashboardHistoryField::ActiveConnections,
            DashboardHistoryField::RoomsCreated,
        ],
    );
    cache.record_refresh_result(Ok(sample(3))).await;
    let view = cache.view().await;
    let entry = &view.history[0];
    assert_eq!(
        entry.active_rooms, None,
        "selecting only connection and room-creation fields must not fall back to active_rooms"
    );
    let serialized = serde_json::to_value(entry).expect("history entry serializes");
    assert_eq!(
        serialized.get("active_connections"),
        Some(&serde_json::json!(1)),
        "active_connections must carry the sampled connection count"
    );
    assert_eq!(
        serialized.get("rooms_created"),
        Some(&serde_json::json!(1)),
        "rooms_created must carry the sampled room-creation count"
    );
}

/// Every history field selects exactly its own JSON projection and never a
/// fallback field.
#[tokio::test(start_paused = true)]
async fn every_history_field_projects_only_its_selected_value() {
    let cases = [
        (
            DashboardHistoryField::ActiveRooms,
            "active_rooms",
            serde_json::json!(3),
        ),
        (
            DashboardHistoryField::RoomsByGame,
            "rooms_by_game",
            serde_json::json!({"game": 3}),
        ),
        (
            DashboardHistoryField::PlayerPercentiles,
            "player_percentiles",
            serde_json::json!({"p50": 2.0}),
        ),
        (
            DashboardHistoryField::GamePercentiles,
            "game_percentiles",
            serde_json::json!({"game": {"p95": 4.0}}),
        ),
        (
            DashboardHistoryField::ActiveConnections,
            "active_connections",
            serde_json::json!(2),
        ),
        (
            DashboardHistoryField::RoomsCreated,
            "rooms_created",
            serde_json::json!(1),
        ),
    ];
    for (field, expected_key, expected_value) in cases {
        let metrics = Arc::new(crate::metrics::ServerMetrics::new());
        metrics.increment_connections();
        metrics.increment_connections();
        metrics.increment_rooms_created();
        let cache = DashboardMetricsCache::new(
            Duration::from_secs(5),
            Duration::from_secs(10),
            metrics,
            1,
            std::slice::from_ref(&field),
        );
        cache.record_refresh_result(Ok(sample(3))).await;
        let view = cache.view().await;
        let entry = &view.history[0];
        let serialized = serde_json::to_value(entry).expect("history entry serializes");
        let object = serialized.as_object().expect("history entry is an object");
        let keys: BTreeSet<&str> = object.keys().map(String::as_str).collect();
        let expected: BTreeSet<&str> = ["fetched_at", expected_key].into_iter().collect();
        assert_eq!(
            keys, expected,
            "{field:?} must project exactly {expected_key} and fetched_at"
        );
        assert_eq!(
            object[expected_key], expected_value,
            "{field:?} must project its sampled value"
        );
    }
}

/// Measure full-history rollover without copying returned dashboard views.
#[test]
#[ignore = "isolated dashboard history rollover profile"]
fn dashboard_history_rollover_profile() {
    let fields = HistoryFields::from_fields(&[DashboardHistoryField::ActiveRooms]);
    let snapshot = sample(1);
    for capacity in [1, 100, 10_000] {
        let mut state = DashboardMetricsCacheState::new(capacity);
        for _ in 0..capacity {
            state.push_history(&snapshot, &fields);
        }
        let started = tokio::time::Instant::now();
        for _ in 0..30_000 {
            state.push_history(std::hint::black_box(&snapshot), &fields);
        }
        assert_eq!(state.history.len(), capacity);
        println!(
            "HISTORY_ROLLOVER capacity={capacity} pushes=30000 elapsed_us={}",
            started.elapsed().as_micros()
        );
        std::hint::black_box(state);
    }
}

/// The staleness gate is a monotonic elapsed decision: with no snapshot it
/// reports stale, a fresh snapshot clears it, and it flips only when
/// tokio time passes `stale_after`. Paused time would keep the gate fresh
/// forever against a wall-clock implementation, so this test pins the
/// decision input, not just the boundary.
#[tokio::test(start_paused = true)]
async fn staleness_gate_decides_on_monotonic_elapsed_time() {
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let stale_after = Duration::from_secs(120);
    let cache = DashboardMetricsCache::new(
        Duration::from_secs(60),
        stale_after,
        metrics,
        1,
        &[DashboardHistoryField::ActiveRooms],
    );

    assert!(
        cache.view().await.stale,
        "no snapshot yet: the cache must report stale"
    );

    let fresh = DashboardMetricsSnapshot {
        rooms_by_game: HashMap::new(),
        player_percentiles: HashMap::new(),
        game_percentiles: HashMap::new(),
        active_rooms: 0,
        active_connections: 0,
        rooms_created: 0,
        fetched_at: jiff::Timestamp::now(),
        fetched_at_instant: tokio::time::Instant::now(),
    };
    cache.inner.write().await.snapshot = Some(fresh);
    assert!(
        !cache.view().await.stale,
        "a fresh snapshot must not report stale"
    );

    // Exactly at the boundary the cache is still fresh; one tick past it
    // the gate flips.
    tokio::time::advance(stale_after).await;
    assert!(
        !cache.view().await.stale,
        "staleness boundary is strict (elapsed > stale_after)"
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(
        cache.view().await.stale,
        "a snapshot older than stale_after must report stale"
    );
}

#[tokio::test]
async fn spawned_refresh_task_does_not_outlive_cache_owner() {
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let cache = Arc::new(DashboardMetricsCache::new(
        Duration::from_secs(60),
        Duration::from_secs(120),
        metrics,
        1,
        &[DashboardHistoryField::ActiveRooms],
    ));
    let database: Arc<dyn GameDatabase> = Arc::new(InMemoryDatabase::new());
    let cache_weak = Arc::downgrade(&cache);
    let database_weak = Arc::downgrade(&database);

    let refresh_task = cache.spawn(Arc::clone(&database));
    drop(cache);
    drop(database);

    tokio::time::timeout(Duration::from_secs(1), refresh_task)
        .await
        .expect("the refresh task should stop when its owner drops")
        .expect("the refresh task should not panic");

    assert!(
        cache_weak.upgrade().is_none(),
        "the refresh task must release the cache when its owner drops"
    );
    assert!(
        database_weak.upgrade().is_none(),
        "the refresh task must release the database when its owner drops"
    );
}

#[tokio::test]
async fn spawned_refresh_task_refreshes_while_cache_is_owned() {
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let cache = Arc::new(DashboardMetricsCache::new(
        Duration::from_secs(60),
        Duration::from_secs(120),
        Arc::clone(&metrics),
        1,
        &[DashboardHistoryField::ActiveRooms],
    ));
    let database: Arc<dyn GameDatabase> = Arc::new(InMemoryDatabase::new());
    let refresh_task = cache.spawn(Arc::clone(&database));

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if metrics.snapshot().await.dashboard_cache.refresh_count > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("an owned cache should complete its initial refresh");

    drop(cache);
    drop(database);
    tokio::time::timeout(Duration::from_secs(1), refresh_task)
        .await
        .expect("the refresh task should stop after the cache drops")
        .expect("the refresh task should not panic");
}

#[tokio::test]
async fn in_flight_refresh_releases_owners_when_cache_drops() {
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let cache = Arc::new(DashboardMetricsCache::new(
        Duration::from_secs(60),
        Duration::from_secs(120),
        metrics,
        1,
        &[DashboardHistoryField::ActiveRooms],
    ));
    let database: Arc<dyn GameDatabase> = Arc::new(InMemoryDatabase::new());
    let cache_weak = Arc::downgrade(&cache);
    let database_weak = Arc::downgrade(&database);
    cache.pause_next_refresh_for_test();
    let refresh_task = cache.spawn(Arc::clone(&database));
    cache.wait_for_paused_refresh_for_test().await;

    drop(cache);
    drop(database);
    tokio::time::timeout(Duration::from_secs(1), refresh_task)
        .await
        .expect("dropping the cache should cancel an in-flight refresh")
        .expect("the refresh task should not panic");

    assert!(
        cache_weak.upgrade().is_none(),
        "an in-flight refresh must not retain the cache"
    );
    assert!(
        database_weak.upgrade().is_none(),
        "cancelling an in-flight refresh must release the database"
    );
}

#[test]
fn history_capacity_scales_with_window() {
    let refresh = Duration::from_secs(5);
    let capacity = DashboardMetricsCache::history_capacity_for_window(refresh, /*window*/ 300);
    assert_eq!(capacity, 60);
}

#[test]
fn history_capacity_clamps_to_at_least_one_sample() {
    let refresh = Duration::from_secs(10);
    let capacity = DashboardMetricsCache::history_capacity_for_window(refresh, /*window*/ 3);
    assert_eq!(capacity, 1);
}

#[test]
fn history_capacity_is_capped() {
    let refresh = Duration::from_secs(1);
    let capacity = DashboardMetricsCache::history_capacity_for_window(
        refresh,
        DASHBOARD_CACHE_HISTORY_MAX_CAPACITY as u64 * 10,
    );
    assert_eq!(capacity, DASHBOARD_CACHE_HISTORY_MAX_CAPACITY);
}

#[test]
#[cfg_attr(miri, ignore)]
fn history_entries_respect_selected_fields() {
    let snapshot = DashboardMetricsSnapshot {
        rooms_by_game: HashMap::from([("game".into(), 5usize)]),
        player_percentiles: HashMap::from([("p50".into(), 3.0)]),
        game_percentiles: HashMap::from([("game".into(), HashMap::from([("p95".into(), 4.0)]))]),
        active_rooms: 42,
        active_connections: 7,
        rooms_created: 9,
        fetched_at: jiff::Timestamp::now(),
        fetched_at_instant: tokio::time::Instant::now(),
    };

    let fields = HistoryFields::from_fields(&[
        DashboardHistoryField::ActiveRooms,
        DashboardHistoryField::PlayerPercentiles,
    ]);

    let entry = DashboardHistoryEntry::from_snapshot(&snapshot, &fields);
    assert_eq!(entry.active_rooms, Some(42));
    assert!(entry.active_connections.is_none());
    assert!(entry.rooms_created.is_none());
    assert!(entry.rooms_by_game.is_none());
    assert!(entry.game_percentiles.is_none());
    let player_data = entry
        .player_percentiles
        .expect("player percentiles should be present");
    assert_eq!(player_data.get("p50"), Some(&3.0));
}
