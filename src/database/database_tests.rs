use super::*;
use crate::protocol::ErrorCode;
use std::collections::HashSet;
use std::sync::Arc;

/// Code-only reads preserve pending visibility, rotation, deletion and storage errors.
#[tokio::test]
async fn room_code_projection_matches_full_room_lifecycle() {
    let database = InMemoryDatabase::new();
    let missing = RoomId::from_u128(999);
    assert_eq!(database.get_room_code(&missing).await.unwrap(), None);
    let room = database
        .create_pending_room_classified(
            "code-query".into(),
            Some("CODE01".into()),
            4,
            true,
            PlayerId::from_u128(1),
            "relay".into(),
            "test".into(),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(!database.is_room_published(&room.id).await.unwrap());
    assert_eq!(
        database.get_room_code(&room.id).await.unwrap(),
        Some(room.code)
    );
    database.publish_room(&room.id).await.unwrap();
    database
        .update_room_code(&room.id, "CODE02".into())
        .await
        .unwrap();
    assert_eq!(
        database.get_room_code(&room.id).await.unwrap(),
        Some("CODE02".into())
    );
    database.pause_next_get_room_by_id_for_test();
    let mut read = Box::pin(database.get_room_code(&room.id));
    assert!(futures_util::poll!(read.as_mut()).is_pending());
    database
        .update_room_code(&room.id, "CODE03".into())
        .await
        .unwrap();
    database.release_paused_get_room_by_id_for_test();
    assert_eq!(read.await.unwrap(), Some("CODE03".into()));
    database
        .fail_get_room_by_id
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(database.get_room_code(&room.id).await.is_err());
    assert!(database.get_room_code(&missing).await.is_err());
    database
        .fail_get_room_by_id
        .store(false, std::sync::atomic::Ordering::Relaxed);
    database.delete_room(&room.id).await.unwrap();
    assert_eq!(database.get_room_code(&room.id).await.unwrap(), None);
}

#[tokio::test]
async fn reconnect_projection_preserves_room_read_errors_and_freshness() {
    let database = InMemoryDatabase::new();
    let actor = PlayerId::from_u128(1);
    let room = database
        .create_room(
            "reconnect-projection".into(),
            None,
            4,
            true,
            actor,
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    database.pause_next_get_room_by_id_for_test();
    let mut read = Box::pin(database.get_room_reconnect_snapshot(&room.id, &actor));
    assert!(futures_util::poll!(read.as_mut()).is_pending());
    let application = Uuid::from_u128(99);
    database
        .set_room_application_id(&room.id, application)
        .await
        .unwrap();
    database
        .update_room_code(&room.id, "FRESH1".into())
        .await
        .unwrap();
    database.release_paused_get_room_by_id_for_test();
    let actual = read.await.unwrap().unwrap();
    assert_eq!(actual.application_id, Some(application));
    assert_eq!(actual.code, "FRESH1");
    assert_eq!(actual.player.unwrap().id, actor);
    database
        .fail_get_room_by_id
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(database
        .get_room_reconnect_snapshot(&room.id, &actor)
        .await
        .is_err());
    assert!(database
        .get_room_reconnect_snapshot(&RoomId::nil(), &actor)
        .await
        .is_err());
}

/// #636/#826: cache pruning shares one coherent row lookup and no replacement buffer.
#[tokio::test]
async fn missing_room_batch_preserves_order_duplicates_pending_rows_and_allocation() {
    let database = InMemoryDatabase::new();
    let live = create_test_room(&database, "batch-live", "BATCH1")
        .await
        .unwrap();
    let pending = database
        .create_pending_room_classified(
            "batch-pending".into(),
            Some("BATCH2".into()),
            2,
            true,
            PlayerId::new_v4(),
            "relay".into(),
            "test".into(),
            None,
            None,
        )
        .await
        .unwrap();
    let first = RoomId::new_v4();
    let last = RoomId::new_v4();
    for input in [
        vec![],
        vec![live.id, pending.id],
        vec![first, live.id, last, first, pending.id],
        vec![last, last],
    ] {
        let expected: Vec<_> = input
            .iter()
            .copied()
            .filter(|id| *id == first || *id == last)
            .collect();
        let mut candidates = input;
        let pointer = candidates.as_ptr();
        let capacity = candidates.capacity();
        database.reset_get_room_by_id_calls_for_test();
        let expected_reads = u32::from(!candidates.is_empty());
        database
            .retain_missing_room_ids(&mut candidates)
            .await
            .unwrap();
        assert_eq!(candidates, expected);
        assert_eq!(candidates.as_ptr(), pointer);
        assert_eq!(candidates.capacity(), capacity);
        assert_eq!(database.get_room_by_id_calls_for_test(), expected_reads);
    }
    for count in [255_usize, 256, 257, 1_000, 4_096] {
        let mut candidates: Vec<_> = (0..count)
            .map(|index| [first, live.id, last, pending.id][index % 4])
            .collect();
        let expected: Vec<_> = candidates
            .iter()
            .copied()
            .filter(|id| *id == first || *id == last)
            .collect();
        let pointer = candidates.as_ptr();
        database.reset_get_room_by_id_calls_for_test();
        database
            .retain_missing_room_ids(&mut candidates)
            .await
            .unwrap();
        assert_eq!(candidates, expected, "batch boundary {count}");
        assert_eq!(candidates.as_ptr(), pointer);
        assert_eq!(
            database.get_room_by_id_calls_for_test(),
            u32::try_from(count.div_ceil(256)).unwrap()
        );
    }
    database
        .fail_get_room_by_id
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let mut candidates = vec![first, live.id];
    assert!(database
        .retain_missing_room_ids(&mut candidates)
        .await
        .is_err());
    assert_eq!(candidates, vec![first, live.id]);
    database
        .fail_get_room_by_id
        .store(false, std::sync::atomic::Ordering::Relaxed);
    database.pause_next_get_room_by_id_for_test();
    let mut read = Box::pin(database.retain_missing_room_ids(&mut candidates));
    assert!(futures_util::poll!(&mut read).is_pending());
    database.delete_room(&live.id).await.unwrap();
    database.release_paused_get_room_by_id_for_test();
    read.await.unwrap();
    assert_eq!(candidates, vec![first, live.id]);
}

/// Background metrics must not consume pauses or observations for room operations.
#[tokio::test]
async fn metrics_collection_does_not_consume_room_operation_read_controls() {
    let database = InMemoryDatabase::new();
    database.reset_get_room_by_id_calls_for_test();
    database.pause_next_get_room_by_id_for_test();
    let mut metrics = Box::pin(database.get_room_metrics_snapshot());
    assert!(futures_util::poll!(&mut metrics).is_ready());
    assert_eq!(database.get_room_by_id_calls_for_test(), 0);
    let room = RoomId::from_u128(1);
    let mut read = Box::pin(database.get_room_lobby_state(&room));
    assert!(futures_util::poll!(&mut read).is_pending());
    database.release_paused_get_room_by_id_for_test();
    assert_eq!(read.await.unwrap(), None);
    assert_eq!(database.get_room_by_id_calls_for_test(), 1);
}

/// Keep one sample coherent when deletion interrupts its collection.
#[tokio::test]
async fn dashboard_sample_stays_consistent_when_a_room_disappears_during_collection() {
    let database = InMemoryDatabase::new();
    let room = database
        .create_room(
            "sample-game".into(),
            Some("SAMPLE".into()),
            4,
            true,
            PlayerId::from_u128(1),
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    database.pause_next_room_metrics_for_test();
    let mut collection = Box::pin(database.get_room_metrics_snapshot());
    assert!(futures_util::poll!(&mut collection).is_pending());
    database.delete_room(&room.id).await.unwrap();
    database.release_paused_room_metrics_for_test();
    let snapshot = collection.await.unwrap();
    assert_eq!(
        snapshot.rooms_by_game.is_empty(),
        snapshot.player_percentiles.is_empty()
    );
    assert_eq!(
        snapshot.rooms_by_game.is_empty(),
        snapshot.game_percentiles.is_empty()
    );
    assert!(snapshot.rooms_by_game.is_empty());
}

/// Preserve historical metrics for empty, pending and mixed-occupancy rooms.
#[tokio::test]
async fn dashboard_sample_preserves_empty_pending_and_mixed_occupancy_statistics() {
    let database = InMemoryDatabase::new();
    let empty = database.get_room_metrics_snapshot().await.unwrap();
    assert!(empty.rooms_by_game.is_empty());
    assert!(empty.player_percentiles.is_empty());
    assert!(empty.game_percentiles.is_empty());
    for (index, occupancy) in [0, 1, 4, 16].into_iter().enumerate() {
        let room = database
            .create_pending_room_classified(
                format!("game-{}", index % 2),
                None,
                32,
                true,
                PlayerId::from_u128(1),
                "relay".into(),
                "test".into(),
                None,
                None,
            )
            .await
            .unwrap();
        let mut rooms = database.rooms.write().await;
        let stored = rooms.get_mut(&room.id).unwrap();
        let template = stored.players.values().next().unwrap().clone();
        stored.players.clear();
        for player in 0..occupancy {
            let mut member = template.clone();
            member.id = PlayerId::from_u128(player + 1);
            stored.players.insert(member.id, member);
        }
    }
    let sample = database.get_room_metrics_snapshot().await.unwrap();
    assert_eq!(
        sample.rooms_by_game,
        database.get_rooms_by_game().await.unwrap()
    );
    assert_eq!(
        sample.player_percentiles,
        database.get_player_count_percentiles().await.unwrap()
    );
    assert_eq!(
        sample.game_percentiles,
        database.get_game_player_percentiles().await.unwrap()
    );
    assert_eq!(sample.rooms_by_game.values().sum::<usize>(), 4);
    assert_eq!(sample.player_percentiles["p50"], 4.0);
    assert_eq!(sample.game_percentiles["game-0"]["p50"], 4.0);
    assert_eq!(sample.game_percentiles["game-1"]["p100"], 16.0);
    database
        .fail_get_room_by_id
        .store(true, std::sync::atomic::Ordering::Release);
    assert!(database.get_room_metrics_snapshot().await.is_err());
}

/// Compare equal dashboard results through combined and separate storage reads.
#[tokio::test]
#[ignore = "isolated dashboard storage collection profile"]
async fn dashboard_storage_collection_profile() {
    let database = InMemoryDatabase::new();
    {
        let mut rooms = database.rooms.write().await;
        for index in 0..20_000 {
            let room = Room::new(
                format!("game-{}", index % 16),
                format!("{index}"),
                16,
                true,
                "relay".into(),
            );
            rooms.insert(room.id, Box::new(room));
        }
    }
    let expected = database.get_room_metrics_snapshot().await.unwrap();
    for attempt in 0..4 {
        for combined in [attempt % 2 == 0, attempt % 2 != 0] {
            let started = tokio::time::Instant::now();
            for _ in 0..20 {
                let result = if combined {
                    database.get_room_metrics_snapshot().await.unwrap()
                } else {
                    RoomMetricsSnapshot {
                        rooms_by_game: database.get_rooms_by_game().await.unwrap(),
                        player_percentiles: database.get_player_count_percentiles().await.unwrap(),
                        game_percentiles: database.get_game_player_percentiles().await.unwrap(),
                    }
                };
                assert_eq!(result, expected);
                std::hint::black_box(result);
            }
            println!("DASHBOARD_COLLECTION attempt={attempt} combined={combined} rooms=20000 samples=20 elapsed_us={}", started.elapsed().as_micros());
        }
    }
}

/// Project every lifecycle state and retain snapshot failure and pending-row semantics.
#[tokio::test]
async fn lobby_state_projection_matches_pending_finalized_and_failed_reads() {
    let database = InMemoryDatabase::new();
    let room = database
        .create_pending_room_classified(
            "projection-game".into(),
            Some("PROJ01".into()),
            4,
            true,
            PlayerId::from_u128(1),
            "relay".into(),
            "test".into(),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(!database.is_room_published(&room.id).await.unwrap());
    for state in [
        crate::protocol::LobbyState::Waiting,
        crate::protocol::LobbyState::Lobby,
        crate::protocol::LobbyState::Finalized,
    ] {
        database
            .rooms
            .write()
            .await
            .get_mut(&room.id)
            .unwrap()
            .lobby_state = state.clone();
        assert_eq!(
            database.get_room_lobby_state(&room.id).await.unwrap(),
            Some(state.clone())
        );
        assert_eq!(
            database.get_room_code_snapshot(&room.id).await.unwrap(),
            Some(RoomCodeSnapshot {
                game_name: room.game_name.clone(),
                code: room.code.clone(),
                authority_player: room.authority_player,
            })
        );
        assert_eq!(
            database.get_room_start_snapshot(&room.id).await.unwrap(),
            Some(RoomStartSnapshot {
                game_name: room.game_name.clone(),
                relay_type: room.relay_type.clone(),
                authority_player: room.authority_player,
                lobby_state: state,
            })
        );
        assert_eq!(
            database
                .get_finalized_room_ready_players(&room.id)
                .await
                .unwrap(),
            Some(vec![])
        );
    }
    database
        .fail_get_room_by_id
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(database.get_room_lobby_state(&room.id).await.is_err());
    assert!(database.get_room_start_snapshot(&room.id).await.is_err());
    assert!(database.get_room_code_snapshot(&room.id).await.is_err());
    database
        .fail_get_room_by_id
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        database
            .get_room_lobby_state(&PlayerId::from_u128(2))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        database
            .get_room_code_snapshot(&PlayerId::from_u128(2))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        database
            .get_room_start_snapshot(&PlayerId::from_u128(2))
            .await
            .unwrap(),
        None
    );
}

/// Preserve identity projection across room states, missing rooms and read failures.
#[tokio::test]
async fn member_id_projection_matches_pending_live_and_missing_membership() {
    let database = InMemoryDatabase::new();
    let member = PlayerId::from_u128(1);
    let room = database
        .create_pending_room_classified(
            "id-projection".into(),
            None,
            4,
            false,
            member,
            "relay".into(),
            "test".into(),
            None,
            None,
        )
        .await
        .unwrap();
    for state in [
        crate::protocol::LobbyState::Waiting,
        crate::protocol::LobbyState::Lobby,
        crate::protocol::LobbyState::Finalized,
    ] {
        database
            .rooms
            .write()
            .await
            .get_mut(&room.id)
            .unwrap()
            .lobby_state = state;
        let mut expected: Vec<_> = database
            .get_room_players(&room.id)
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.id)
            .collect();
        let mut actual = database.get_room_player_ids(&room.id).await.unwrap();
        expected.sort_unstable();
        actual.sort_unstable();
        assert_eq!(actual, expected);
        assert_eq!(actual, vec![member]);
    }
    database.fail_get_room_players_for_test(true);
    assert!(database.get_room_player_ids(&room.id).await.is_err());
    database.fail_get_room_players_for_test(false);
    database
        .rooms
        .write()
        .await
        .get_mut(&room.id)
        .unwrap()
        .players
        .clear();
    assert!(database
        .get_room_player_ids(&room.id)
        .await
        .unwrap()
        .is_empty());
    assert!(database
        .get_room_player_ids(&PlayerId::from_u128(2))
        .await
        .unwrap()
        .is_empty());
}

/// Filter candidates from one stored snapshot without changing order or duplicates.
#[tokio::test]
async fn stored_member_filter_preserves_candidates_and_failure_state() {
    let database = InMemoryDatabase::new();
    let member = PlayerId::from_u128(1);
    let absent = PlayerId::from_u128(2);
    let room = database
        .create_pending_room_classified(
            "filter".into(),
            None,
            4,
            false,
            member,
            "relay".into(),
            "test".into(),
            None,
            None,
        )
        .await
        .unwrap();
    let second = PlayerId::from_u128(3);
    let mut second_player = room.players[&member].clone();
    second_player.id = second;
    second_player.name = "Second".into();
    assert!(database
        .add_player_to_room(&room.id, second_player)
        .await
        .unwrap());
    for state in [
        crate::protocol::LobbyState::Waiting,
        crate::protocol::LobbyState::Lobby,
        crate::protocol::LobbyState::Finalized,
    ] {
        database
            .rooms
            .write()
            .await
            .get_mut(&room.id)
            .unwrap()
            .lobby_state = state;
        for input in [
            vec![],
            vec![absent],
            vec![member],
            vec![absent, member, member, absent],
            vec![second, absent, member, second],
        ] {
            let expected: Vec<_> = input
                .iter()
                .copied()
                .filter(|id| *id == member || *id == second)
                .collect();
            let mut candidates = input;
            database
                .retain_room_player_ids(&room.id, &mut candidates)
                .await
                .unwrap();
            assert_eq!(candidates, expected);
        }
    }
    let mut candidates = vec![member, absent, member];
    database.fail_get_room_players_for_test(true);
    assert!(database
        .retain_room_player_ids(&room.id, &mut candidates)
        .await
        .is_err());
    assert_eq!(candidates, vec![member, absent, member]);
    database.fail_get_room_players_for_test(false);
    database
        .retain_room_player_ids(&absent, &mut candidates)
        .await
        .unwrap();
    assert!(candidates.is_empty());
    database
        .rooms
        .write()
        .await
        .get_mut(&room.id)
        .unwrap()
        .players
        .clear();
    candidates.push(member);
    database
        .retain_room_player_ids(&room.id, &mut candidates)
        .await
        .unwrap();
    assert!(candidates.is_empty());
}

/// The server-wide room-cap pause hooks must stay usable from the
/// packaged crate's own test surface (their other caller lives in a test
/// file excluded from packaging), and `get_total_room_count` must report
/// the exact live-room row count.
#[tokio::test]
async fn total_room_count_reports_exact_rows_and_supports_pauses() {
    let database = Arc::new(InMemoryDatabase::new());
    database
        .create_room(
            "count-game".to_string(),
            Some("COUNT1".to_string()),
            4,
            true,
            crate::protocol::PlayerId::new_v4(),
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("fixture room created");

    database.pause_next_get_total_room_count_for_test();
    let paused_database = Arc::clone(&database);
    let read_task = tokio::spawn(async move { paused_database.get_total_room_count().await });
    database
        .wait_for_paused_get_total_room_count_for_test()
        .await;
    database.release_paused_get_total_room_count_for_test();
    assert_eq!(
        read_task
            .await
            .expect("count task completes")
            .expect("total count reads"),
        1,
        "one live room row must count as one"
    );
}

#[test]
fn test_percentile_index_rounds_without_overflow() {
    let cases = [
        (0, 500, 0, "empty index range"),
        (1, 500, 1, "half rounds upward"),
        (9, 500, 5, "median of ten values"),
        (999, 999, 998, "p99.9 boundary"),
        (usize::MAX, 1_000, usize::MAX, "maximum rank"),
        (usize::MAX, usize::MAX, usize::MAX, "percentile clamps"),
    ];

    for (max_index, per_mille, expected, description) in cases {
        assert_eq!(
            percentile_index(max_index, per_mille),
            expected,
            "{description}: max_index={max_index}, per_mille={per_mille}"
        );
    }
}

#[test]
fn test_percentile_uses_exact_integer_ranks() {
    let values = [0, 10, 20, 30, 40, 50, 60, 70, 80, 90];
    assert_eq!(percentile(&values, 500), 50.0);
    assert_eq!(percentile(&values, 900), 80.0);
    assert_eq!(percentile(&values, 999), 90.0);
    assert_eq!(percentile(&[], 999), 0.0);
}

#[test]
#[cfg_attr(miri, ignore)]
fn occupancy_distribution_matches_sorted_ranks_for_repeated_and_extreme_sizes() {
    for sizes in [
        vec![],
        vec![0],
        vec![usize::MAX],
        vec![0, 255, 256, usize::MAX],
        (0..1024).map(|index| (index * 17) % 256).collect(),
    ] {
        let mut distribution = PlayerCountDistribution::default();
        for &size in &sizes {
            distribution.record(size);
        }
        let mut sorted = sizes.clone();
        sorted.sort_unstable();
        for rank in 0..=1001 {
            assert_eq!(
                distribution.percentile(rank),
                percentile(&sorted, rank),
                "sizes={}, rank={rank}",
                sizes.len()
            );
        }
        assert_eq!(
            distribution.frequencies.len(),
            sizes.iter().collect::<HashSet<_>>().len()
        );
    }
    let mut repeated = PlayerCountDistribution::default();
    for _ in 0..100_000 {
        repeated.record(16);
    }
    assert_eq!(repeated.frequencies.len(), 1);
    assert_eq!(repeated.percentile(999), 16.0);
}

#[tokio::test]
async fn game_metrics_preserve_exact_counts_and_percentiles() {
    let database = InMemoryDatabase::new();
    assert!(database.get_rooms_by_game().await.unwrap().is_empty());
    assert!(database
        .get_player_count_percentiles()
        .await
        .unwrap()
        .is_empty());
    assert!(database
        .get_game_player_percentiles()
        .await
        .unwrap()
        .is_empty());
    for (index, (game, count)) in [("水", 0), ("水", 2), ("水", 4), ("水", 1), ("other", 3)]
        .into_iter()
        .enumerate()
    {
        let room = create_test_room(&database, game, &format!("MET{index:03}"))
            .await
            .unwrap();
        let mut rooms = database.rooms.write().await;
        let room = rooms.get_mut(&room.id).unwrap();
        room.players.clear();
        for _ in 0..count {
            let player = member("metrics");
            room.players.insert(player.id, player);
        }
    }
    assert_eq!(
        database.get_rooms_by_game().await.unwrap(),
        HashMap::from([("水".to_string(), 4), ("other".to_string(), 1),])
    );
    let overall = database.get_player_count_percentiles().await.unwrap();
    let per_game = database.get_game_player_percentiles().await.unwrap();
    for (key, global, water) in [
        ("p50", 2.0, 2.0),
        ("p90", 4.0, 4.0),
        ("p99", 4.0, 4.0),
        ("p99_5", 4.0, 4.0),
        ("p99_9", 4.0, 4.0),
        ("p100", 4.0, 4.0),
    ] {
        assert_eq!(overall.get(key), Some(&global), "overall {key}");
        assert_eq!(per_game["水"].get(key), Some(&water), "water {key}");
        assert_eq!(per_game["other"].get(key), Some(&3.0), "other {key}");
    }
    assert_eq!(overall.len(), 6);
    assert_eq!(per_game.len(), 2);
    assert!(per_game.values().all(|values| values.len() == 6));
}

// NOTE: These tests run under Miri. `InMemoryDatabase::create_room` calls
// `jiff::Timestamp::now()` (which invokes `clock_gettime(CLOCK_REALTIME)`), but the
// Miri job runs with `-Zmiri-disable-isolation`, so that syscall is serviced
// rather than aborting the run. The `tokio::spawn`-based concurrency tests below
// also run under Miri (the default `#[tokio::test]` current-thread runtime is
// interpretable) — a useful place for Miri's data-race detection.

/// Helper: create a room with the given game name and room code using sensible defaults.
pub(super) async fn create_test_room(
    db: &InMemoryDatabase,
    game_name: &str,
    room_code: &str,
) -> Result<Room> {
    db.create_room(
        game_name.to_string(),
        Some(room_code.to_string()),
        4,
        true,
        Uuid::new_v4(),
        "relay".to_string(),
        "us-east-1".to_string(),
        None,
    )
    .await
}

/// #636: application cap reads do not wait for unrelated room storage writes.
#[tokio::test]
async fn application_room_counts_do_not_wait_for_room_table() {
    let database = InMemoryDatabase::new();
    let room = create_test_room(&database, "application-count", "COUNT1")
        .await
        .unwrap();
    let application = Uuid::from_u128(1);
    database
        .set_room_application_id(&room.id, application)
        .await
        .unwrap();
    let _rooms = database.rooms.write().await;
    for (id, expected) in [(application, 1), (Uuid::from_u128(2), 0)] {
        let mut count = Box::pin(database.get_application_room_count(&id));
        assert!(
            matches!(futures_util::poll!(count.as_mut()), std::task::Poll::Ready(Ok(actual)) if actual == expected)
        );
    }
}

/// #636: waiting for index admission cannot split a storage commit.
#[tokio::test(start_paused = true)]
async fn application_room_counts_cancel_before_mutation_commit() {
    for operation in 0..8 {
        let database = InMemoryDatabase::new();
        let room = create_test_room(&database, "count-cancel", "COUNT1")
            .await
            .unwrap();
        let application = Uuid::from_u128(1);
        database
            .set_room_application_id(&room.id, application)
            .await
            .unwrap();
        let pending = database
            .create_pending_room_classified(
                "count-cancel".into(),
                Some("PENDING".into()),
                4,
                true,
                Uuid::from_u128(2),
                "relay".into(),
                "test".into(),
                Some(application),
                None,
            )
            .await
            .unwrap();
        database
            .abandon_room(&pending.id, &Uuid::from_u128(2))
            .await
            .unwrap();
        tokio::time::advance(std::time::Duration::from_secs(10)).await;
        let before = database.rooms.read().await.clone();
        let fence = database.application_room_counts.write().await;
        let before_counts = fence.counts.clone();
        let mut mutation = Box::pin(async {
            match operation {
                0 => {
                    database
                        .create_room(
                            "new".into(),
                            None,
                            4,
                            true,
                            Uuid::from_u128(3),
                            "relay".into(),
                            "test".into(),
                            Some(application),
                        )
                        .await
                        .unwrap();
                }
                1 => {
                    database.delete_room(&room.id).await.unwrap();
                }
                2 => {
                    database
                        .set_room_application_id(&room.id, Uuid::from_u128(4))
                        .await
                        .unwrap();
                }
                3 => {
                    database.clear_room_application_id(&room.id).await.unwrap();
                }
                4 => {
                    database
                        .clear_room_application_id_if_matches(&room.id, application)
                        .await
                        .unwrap();
                }
                5 => {
                    database.delete_room_if_pending(&pending.id).await.unwrap();
                }
                6 => {
                    database
                        .cleanup_expired_rooms(
                            jiff::SignedDuration::ZERO,
                            jiff::SignedDuration::ZERO,
                            &HashSet::new(),
                        )
                        .await
                        .unwrap();
                }
                _ => {
                    database.lease_room_cleanup().await.unwrap();
                }
            }
        });
        assert!(
            futures_util::poll!(mutation.as_mut()).is_pending(),
            "operation {operation} must wait for index admission"
        );
        assert!(
            database.rooms.try_read().is_err(),
            "operation {operation} owns the primary fence"
        );
        drop(mutation);
        drop(fence);
        let after = database.rooms.read().await;
        assert_eq!(after.len(), before.len(), "operation {operation}");
        for (id, previous) in before {
            let current = after.get(&id).unwrap();
            assert_eq!(
                current.application_id, previous.application_id,
                "operation {operation}"
            );
            assert_eq!(current.code, previous.code, "operation {operation}");
            assert_eq!(
                current.last_activity, previous.last_activity,
                "operation {operation}"
            );
        }
        assert_eq!(
            database.application_room_counts.read().await.counts,
            before_counts,
            "operation {operation}"
        );
    }
}

/// #636: the index retains no entry for an application after its final room leaves.
#[tokio::test]
async fn application_room_counts_remove_empty_entries() {
    let database = InMemoryDatabase::new();
    let room = create_test_room(&database, "count-prune", "COUNT1")
        .await
        .unwrap();
    for id in 0..32 {
        database
            .set_room_application_id(&room.id, Uuid::from_u128(id))
            .await
            .unwrap();
        assert_eq!(
            database.application_room_counts.read().await.counts.len(),
            1
        );
    }
    database.clear_room_application_id(&room.id).await.unwrap();
    assert!(database
        .application_room_counts
        .read()
        .await
        .counts
        .is_empty());
}

/// A `delete_room` future dropped while parked on a contended lock must
/// not tear the primary commit from the liveness-stamp removal: every
/// guard is acquired before any mutation, so a dropped future leaves the
/// room and its stamp exactly as they were. An orphaned liveness entry
/// keyed by a deleted room has no sweep and would otherwise live forever.
#[tokio::test]
async fn dropped_delete_room_cannot_tear_the_primary_commit_from_the_liveness_stamp() {
    let db = Arc::new(InMemoryDatabase::new());
    let room = create_test_room(&db, "torn_delete", "DROP01")
        .await
        .expect("room created");
    let room_id = room.id;

    let gate = db.room_liveness_monotonic.write().await;
    let task_db = Arc::clone(&db);
    let task = tokio::spawn(async move { task_db.delete_room(&room_id).await });
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    task.abort();
    drop(gate);

    assert!(
        db.rooms.read().await.contains_key(&room_id),
        "a dropped delete_room must not commit the rooms removal"
    );
    assert!(
        db.room_liveness_monotonic
            .read()
            .await
            .contains_key(&room_id),
        "a dropped delete_room must not remove the liveness stamp"
    );
}

/// A `create_room` future dropped while parked on a contended lock must
/// not commit a room whose monotonic GC stamp was never written: that
/// torn state silently degrades the room to the wall-clock GC fallback.
#[tokio::test]
async fn dropped_create_room_cannot_commit_a_room_without_its_liveness_stamp() {
    let db = Arc::new(InMemoryDatabase::new());

    let gate = db.room_liveness_monotonic.write().await;
    let task_db = Arc::clone(&db);
    let task =
        tokio::spawn(async move { create_test_room(&task_db, "torn_create", "DROP02").await });
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    task.abort();
    drop(gate);

    assert!(
        db.rooms.read().await.is_empty(),
        "a dropped create_room must not commit the room row"
    );
    assert!(
        db.room_codes.read().await.is_empty(),
        "a dropped create_room must not commit the room code"
    );
    assert!(
        db.room_liveness_monotonic.read().await.is_empty(),
        "a dropped create_room must not leave the stamp unwritten behind a committed room"
    );
}

/// The cleanup-claim dedupe runs entirely on monotonic tokio time: a
/// claim blocks re-cleanup for `CLEANUP_RECLAIM_WINDOW` (inclusive
/// expiry: at exactly `claim + window` the window is closed), then
/// expires so a re-created room can be cleaned again; the maintenance
/// prune forgets entries once they reach `CLEANUP_EVENT_RETENTION`.
/// Paused time proves the boundaries without any real waiting — and
/// would fail against a wall-clock implementation, since advancing tokio
/// time does not move the wall clock.
#[tokio::test(start_paused = true)]
async fn cleanup_claim_and_prune_boundaries_run_on_monotonic_time() {
    let db = InMemoryDatabase::new();
    let room_id = Uuid::new_v4();
    let instance = Uuid::new_v4();
    let window = std::time::Duration::try_from(CLEANUP_RECLAIM_WINDOW).expect("positive window");
    let retention =
        std::time::Duration::try_from(CLEANUP_EVENT_RETENTION).expect("positive retention");

    // First claim wins.
    assert!(db
        .try_claim_room_cleanup(&room_id, "empty_cleanup", &instance)
        .await
        .expect("first claim succeeds"));

    // One tick inside the window a re-claim is blocked; exactly at the
    // boundary the window has expired and the claim is taken over.
    tokio::time::advance(window - std::time::Duration::from_secs(1)).await;
    assert!(
        !db.try_claim_room_cleanup(&room_id, "empty_cleanup", &instance)
            .await
            .expect("re-claim inside the window is blocked"),
        "the same cleanup must stay claimed until the window elapses"
    );
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    assert!(
        db.try_claim_room_cleanup(&room_id, "empty_cleanup", &instance)
            .await
            .expect("re-claim at the window boundary succeeds"),
        "a room re-created and re-emptied after the window must be cleanable again"
    );

    // Different cleanup types and rooms never interfere; they are claimed
    // one tick before the first entry's window boundary to keep the ages
    // distinct for the prune assertions below.
    tokio::time::advance(window - std::time::Duration::from_secs(1)).await;
    assert!(db
        .try_claim_room_cleanup(&room_id, "inactive_cleanup", &instance)
        .await
        .expect("a different cleanup type claims independently"));
    assert!(db
        .try_claim_room_cleanup(&Uuid::new_v4(), "empty_cleanup", &instance)
        .await
        .expect("a different room claims independently"));

    // The retention prune forgets an entry exactly when it reaches the
    // retention age (inclusive expiry), and nothing before that. Advance
    // so the takeover entry is exactly retention-old while the two fresh
    // claims are one window younger.
    tokio::time::advance(retention - (window - std::time::Duration::from_secs(1))).await;
    let deleted = db
        .cleanup_old_room_cleanup_events()
        .await
        .expect("prune succeeds");
    assert_eq!(
        deleted, 1,
        "exactly the entry that reached the retention boundary is forgotten"
    );

    // The remaining claims age out the same way; pruning is idempotent.
    tokio::time::advance(window).await;
    let deleted = db
        .cleanup_old_room_cleanup_events()
        .await
        .expect("prune succeeds");
    assert_eq!(
        deleted, 2,
        "both remaining entries reach retention and are forgotten together"
    );
    let deleted = db
        .cleanup_old_room_cleanup_events()
        .await
        .expect("prune succeeds");
    assert_eq!(deleted, 0, "pruning is idempotent");
}

#[test]
fn authority_denials_map_to_their_exact_wire_contract() {
    for (denial, reason, error_code) in [
        (
            AuthorityDenial::NotSupported,
            "Room does not support authority",
            ErrorCode::AuthorityNotSupported,
        ),
        (
            AuthorityDenial::AlreadyHeld,
            "Another player already has authority",
            ErrorCode::AuthorityConflict,
        ),
        (
            AuthorityDenial::NotAMember,
            "Player not found in room",
            ErrorCode::AuthorityDenied,
        ),
        (
            AuthorityDenial::NotHeld,
            "You do not have authority to release",
            ErrorCode::AuthorityDenied,
        ),
        (
            AuthorityDenial::RoomNotFound,
            "Room not found",
            ErrorCode::RoomNotFound,
        ),
        (
            AuthorityDenial::StorageError,
            "Storage error",
            ErrorCode::StorageError,
        ),
    ] {
        assert_eq!(denial.reason(), reason, "{denial:?} reason");
        assert_eq!(denial.error_code(), error_code, "{denial:?} code");
    }
}

#[tokio::test]
async fn test_create_room_generates_unique_ids() {
    let db = InMemoryDatabase::new();
    let mut ids = HashSet::new();
    let count = 100;

    for i in 0..count {
        let room_code = format!("ROOM{i:03}");
        let room = create_test_room(&db, "uniqueness_game", &room_code)
            .await
            .expect("room creation should succeed");
        ids.insert(room.id);
    }

    assert_eq!(
        ids.len(),
        count,
        "all {count} room IDs must be distinct, but only {} unique IDs found",
        ids.len()
    );
}

#[tokio::test]
async fn test_create_room_id_is_retrievable_by_id() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "lookup_game", "LOOK01")
        .await
        .expect("room creation should succeed");

    let fetched = db
        .get_room_by_id(&room.id)
        .await
        .expect("get_room_by_id should not error")
        .expect("room should exist in the rooms map");

    assert_eq!(fetched.id, room.id);
    assert_eq!(fetched.code, room.code);
    assert_eq!(fetched.game_name, room.game_name);
}

#[tokio::test]
async fn test_create_room_room_code_collision_rejected() {
    let db = InMemoryDatabase::new();

    create_test_room(&db, "game1", "TEST01")
        .await
        .expect("first room creation should succeed");

    let result = create_test_room(&db, "game1", "TEST01").await;
    assert!(
        result.is_err(),
        "duplicate room code for the same game must be rejected"
    );

    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("already exists"),
        "error message should contain 'already exists', got: {err_msg}"
    );
}

#[tokio::test]
async fn room_code_collision_has_typed_classification() {
    let db = InMemoryDatabase::new();
    create_test_room(&db, "typed_collision", "TAKEN1")
        .await
        .expect("fixture room should be created");

    let error = db
        .create_room_classified(
            "typed_collision".to_string(),
            Some("TAKEN1".to_string()),
            4,
            true,
            Uuid::new_v4(),
            "relay".to_string(),
            "us-east-1".to_string(),
            None,
            None,
        )
        .await
        .expect_err("duplicate code should be classified");

    assert!(matches!(
        error,
        CreateRoomError::RoomCodeCollision {
            ref game_name,
            ref room_code,
        } if game_name == "typed_collision" && room_code == "TAKEN1"
    ));
}

#[tokio::test]
async fn classified_direct_creation_is_visible_on_return() {
    let db = InMemoryDatabase::new();
    let room = db
        .create_room_classified(
            "classified_direct".into(),
            Some("DIRECT".into()),
            4,
            true,
            Uuid::new_v4(),
            "relay".into(),
            "us-east-1".into(),
            None,
            None,
        )
        .await
        .expect("classified direct creation succeeds");
    assert_eq!(
        db.get_room("classified_direct", "DIRECT")
            .await
            .expect("room lookup succeeds")
            .map(|visible| visible.id),
        Some(room.id)
    );
    assert!(db.pending_room_ids().await.unwrap().is_empty());
}

/// Regression #1298: refused grants preserve the current authority and room state.
#[tokio::test]
async fn test_update_room_authority_absent_member_preserves_current_authority() {
    for supports_authority in [false, true] {
        let db = InMemoryDatabase::new();
        let creator = Uuid::new_v4();
        let room = db
            .create_room(
                "authority-membership".into(),
                Some("AUTH01".into()),
                4,
                supports_authority,
                creator,
                "relay".into(),
                "region".into(),
                None,
            )
            .await
            .unwrap();
        let peer = member("present peer");
        assert!(db.add_player_to_room(&room.id, peer.clone()).await.unwrap());
        let spectator = spectator("observer");
        assert!(db
            .add_spectator_to_room(&room.id, spectator.clone())
            .await
            .unwrap());
        let departed = member("departed peer");
        assert!(db
            .add_player_to_room(&room.id, departed.clone())
            .await
            .unwrap());
        assert!(db
            .remove_player_from_room(&room.id, &departed.id)
            .await
            .unwrap()
            .is_some());

        for target in [Uuid::new_v4(), spectator.id, departed.id] {
            let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
            assert!(
                !db.update_room_authority(&room.id, Some(target))
                    .await
                    .unwrap(),
                "supports_authority={supports_authority}, target={target}"
            );
            let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
            assert_eq!(after.authority_player, before.authority_player);
            assert_eq!(
                serde_json::to_value(&after.players).unwrap(),
                serde_json::to_value(&before.players).unwrap()
            );
            assert_eq!(after.last_activity, before.last_activity);
            assert_eq!(after.ready_players, before.ready_players);
        }
        assert_eq!(
            db.update_room_authority(&room.id, None).await.unwrap(),
            supports_authority
        );
        assert!(!db
            .update_room_authority(&room.id, Some(departed.id))
            .await
            .unwrap());
        assert_eq!(
            db.get_room_by_id(&room.id)
                .await
                .unwrap()
                .unwrap()
                .authority_player,
            None
        );
        for target in [Some(peer.id), Some(peer.id), None, Some(creator)] {
            assert_eq!(
                db.update_room_authority(&room.id, target).await.unwrap(),
                supports_authority
            );
            let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
            assert_eq!(
                after.authority_player,
                if supports_authority { target } else { None }
            );
            for player in after.players.values() {
                assert_eq!(
                    player.is_authority,
                    after.authority_player == Some(player.id)
                );
            }
        }
        assert!(!db
            .update_room_authority(&Uuid::new_v4(), Some(creator))
            .await
            .unwrap());
    }
}

// --- BUG-1: room lifecycle GC (activity refresh + reconnection-aware GC) ---

fn member(name: &str) -> PlayerInfo {
    PlayerInfo {
        id: Uuid::new_v4(),
        name: name.to_string(),
        is_authority: false,
        is_ready: false,
        connected_at: Some(jiff::Timestamp::now()),
        connection_info: None,
        epoch: None,
        seq: None,
        sender_index: None,
        region_id: "us-east-1".to_string(),
        game_data_codecs: None,
        game_data_format: None,
    }
}

fn spectator(name: &str) -> SpectatorInfo {
    SpectatorInfo {
        id: Uuid::new_v4(),
        name: name.to_string(),
        connected_at: Some(jiff::Timestamp::now()),
        sender_index: None,
        game_data_codecs: None,
        game_data_format: None,
    }
}

/// Regression #1304: a refused second role must not count as activity or a join.
#[tokio::test(start_paused = true)]
async fn cross_role_admission_preserves_membership_clocks_and_session_counts() {
    for spectator_first in [false, true] {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "exclusive_roles", "ROLE01")
            .await
            .unwrap();
        let player = member("member");
        let mut watcher = spectator("watcher");
        watcher.id = player.id;
        if spectator_first {
            assert!(db
                .add_spectator_to_room(&room.id, watcher.clone())
                .await
                .unwrap());
        } else {
            assert!(db
                .add_player_to_room(&room.id, player.clone())
                .await
                .unwrap());
        }
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        let RoomLiveness::Live(activity) = db.room_liveness_monotonic.read().await[&room.id] else {
            panic!("admitted room must have a live clock");
        };
        let joined = db.session_records.snapshot().active[0].clone();
        tokio::time::advance(std::time::Duration::from_secs(10)).await;
        let admitted = if spectator_first {
            db.add_player_to_room(&room.id, player.clone())
                .await
                .unwrap()
        } else {
            db.add_spectator_to_room(&room.id, watcher.clone())
                .await
                .unwrap()
        };
        assert!(!admitted, "spectator_first={spectator_first}");
        let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(after.last_activity, before.last_activity);
        assert_eq!(after.authority_player, before.authority_player);
        assert_eq!(after.ready_players, before.ready_players);
        assert_eq!(
            serde_json::to_value(after.players).unwrap(),
            serde_json::to_value(before.players).unwrap()
        );
        assert_eq!(
            serde_json::to_value(after.spectators).unwrap(),
            serde_json::to_value(before.spectators).unwrap()
        );
        assert!(
            matches!(db.room_liveness_monotonic.read().await[&room.id], RoomLiveness::Live(current) if current == activity)
        );
        let refused = db.session_records.snapshot().active[0].clone();
        assert_eq!(refused.players_joined, joined.players_joined);
        assert_eq!(refused.spectators_joined, joined.spectators_joined);
        if spectator_first {
            assert!(db
                .remove_spectator_from_room(&room.id, &player.id)
                .await
                .unwrap()
                .is_some());
            assert!(db.add_player_to_room(&room.id, player).await.unwrap());
        } else {
            assert!(db
                .remove_player_from_room(&room.id, &player.id)
                .await
                .unwrap()
                .is_some());
            assert!(db.add_spectator_to_room(&room.id, watcher).await.unwrap());
        }
    }
}

/// Regression #1304: both roles compete for one membership under the room lock.
#[tokio::test]
async fn concurrent_cross_role_admission_has_one_winner_and_one_join_record() {
    for spectator_first in [false, true] {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "exclusive_role_race", "ROLE02")
            .await
            .unwrap();
        let player = member("member");
        let mut watcher = spectator("watcher");
        watcher.id = player.id;
        let id = player.id;
        let room_guard = db.rooms.write().await;
        let player_join = db.add_player_to_room(&room.id, player);
        let spectator_join = db.add_spectator_to_room(&room.id, watcher);
        tokio::pin!(player_join, spectator_join);
        if spectator_first {
            assert!(futures_util::poll!(&mut spectator_join).is_pending());
            assert!(futures_util::poll!(&mut player_join).is_pending());
        } else {
            assert!(futures_util::poll!(&mut player_join).is_pending());
            assert!(futures_util::poll!(&mut spectator_join).is_pending());
        }
        drop(room_guard);
        let (player_joined, spectator_joined) = if spectator_first {
            let (spectator_result, player_result) =
                tokio::join!(biased; spectator_join, player_join);
            (player_result.unwrap(), spectator_result.unwrap())
        } else {
            let (player_result, spectator_result) =
                tokio::join!(biased; player_join, spectator_join);
            (player_result.unwrap(), spectator_result.unwrap())
        };
        assert_ne!(player_joined, spectator_joined);
        assert_eq!(spectator_joined, spectator_first);
        let room = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(room.players.contains_key(&id), player_joined);
        assert_eq!(room.spectators.contains_key(&id), spectator_joined);
        let record = &db.session_records.snapshot().active[0];
        assert_eq!(record.players_joined, 1 + u64::from(player_joined));
        assert_eq!(record.spectators_joined, u64::from(spectator_joined));
    }
}

/// Backdate a room's timestamps so it looks stale to the GC without waiting
/// wall-clock time. Reaches the in-memory map directly (same module).
pub(super) async fn age_room(db: &InMemoryDatabase, room_id: &RoomId, age: jiff::SignedDuration) {
    let now = jiff::Timestamp::now();
    {
        let mut rooms = db.rooms.write().await;
        let room = rooms.get_mut(room_id).expect("room exists");
        room.created_at = now - age;
        room.last_activity = now - age;
    }
    // Emulate genuine aging: the monotonic GC stamp moves in lockstep so
    // cleanup decisions see a room that has truly been idle for `age`.
    // The emulated idle duration is stored directly rather than subtracted
    // from the clock, which would panic on hosts with a young monotonic
    // epoch.
    let mut liveness = db.room_liveness_monotonic.write().await;
    liveness.insert(
        *room_id,
        RoomLiveness::AgedFor(std::time::Duration::try_from(age).expect("test ages are positive")),
    );
}

fn is_fresh(ts: jiff::Timestamp) -> bool {
    jiff::Timestamp::now().duration_since(ts) < jiff::SignedDuration::from_mins(1)
}

#[tokio::test]
/// A refused spectator retry must preserve its snapshot and join count.
async fn duplicate_spectator_admission_preserves_snapshot_and_counts() {
    for cap in [None, Some(1), Some(2)] {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "duplicate_spectator", "DUP003")
            .await
            .unwrap();
        db.rooms
            .write()
            .await
            .get_mut(&room.id)
            .unwrap()
            .max_spectators = cap;
        let watcher = spectator("original");
        assert!(db
            .add_spectator_to_room(&room.id, watcher.clone())
            .await
            .unwrap());
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        let mut duplicate = watcher.clone();
        duplicate.name = "replacement".to_string();
        assert!(
            !db.add_spectator_to_room(&room.id, duplicate).await.unwrap(),
            "cap={cap:?}"
        );
        let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(after.spectators).unwrap(),
            serde_json::to_value(before.spectators).unwrap()
        );
        assert_eq!(after.last_activity, before.last_activity);
        assert_eq!(db.session_records.snapshot().active[0].spectators_joined, 1);
        assert!(db
            .remove_spectator_from_room(&room.id, &watcher.id)
            .await
            .unwrap()
            .is_some());
        assert!(db.add_spectator_to_room(&room.id, watcher).await.unwrap());
        assert_eq!(db.session_records.snapshot().active[0].spectators_joined, 2);
    }
}

#[tokio::test]
/// Duplicate admission futures must share one successful membership.
async fn concurrent_duplicate_admission_adds_exactly_one_membership() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "duplicate_race", "DUP002")
        .await
        .unwrap();
    let player = member("one membership");
    let duplicate = player.clone();
    let (first, second) = tokio::join!(
        db.add_player_to_room(&room.id, player),
        db.add_player_to_room(&room.id, duplicate)
    );
    assert_ne!(first.unwrap(), second.unwrap());
    assert_eq!(db.get_room_players(&room.id).await.unwrap().len(), 2);
    assert_eq!(db.session_records.snapshot().active[0].players_joined, 2);
}

#[tokio::test]
/// Spare capacity must not let a retry replace an existing player.
async fn duplicate_player_admission_preserves_member_and_session_counts() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "duplicate_member", "DUP001")
        .await
        .unwrap();
    let creator = room.players.values().next().unwrap().clone();
    for full in [false, true] {
        if full {
            for _ in 1..room.max_players {
                assert!(db
                    .add_player_to_room(&room.id, member("peer"))
                    .await
                    .unwrap());
            }
        }
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        let counts = db.session_records.snapshot();
        let mut duplicate = creator.clone();
        duplicate.name = "replacement".to_string();
        duplicate.connection_info = None;
        assert!(
            !db.add_player_to_room(&room.id, duplicate).await.unwrap(),
            "full={full}"
        );
        let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&after.players).unwrap(),
            serde_json::to_value(&before.players).unwrap()
        );
        assert_eq!(after.players.len(), before.players.len());
        assert_eq!(after.last_activity, before.last_activity);
        assert_eq!(after.authority_player, before.authority_player);
        assert_eq!(after.ready_players, before.ready_players);
        assert_eq!(
            db.session_records.snapshot().active[0].players_joined,
            counts.active[0].players_joined
        );
    }
    assert!(db
        .remove_player_from_room(&room.id, &creator.id)
        .await
        .unwrap()
        .is_some());
    assert!(db.add_player_to_room(&room.id, creator).await.unwrap());
}

/// A join must refresh `last_activity`: without it, a room that fills up
/// long after creation keeps a stale timestamp and is reaped mid-game
/// (`inactive_room_timeout` measured from creation, BUG-1 corollary A).
#[tokio::test]
async fn add_player_to_room_refreshes_last_activity() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "activity_game", "ACT001")
        .await
        .expect("room creation should succeed");
    age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;

    assert!(db
        .add_player_to_room(&room.id, member("Joiner"))
        .await
        .expect("add_player_to_room should not error"));

    let after = db
        .get_room_by_id(&room.id)
        .await
        .expect("get_room_by_id should not error")
        .expect("room exists");
    assert!(
        is_fresh(after.last_activity),
        "joining must refresh last_activity so an active room is not reaped mid-game"
    );
}

/// #636: absent departures retain readiness repair without waiting for liveness.
#[tokio::test]
async fn absent_player_removal_skips_liveness_and_preserves_room_state() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "absent-removal", "ABSENT")
        .await
        .unwrap();
    let creator = *room.players.keys().next().unwrap();
    assert!(db.transition_room_to_lobby(&room.id).await.unwrap());
    db.toggle_player_ready(&room.id, &creator)
        .await
        .unwrap()
        .unwrap();
    let absent = Uuid::nil();
    db.rooms
        .write()
        .await
        .get_mut(&room.id)
        .unwrap()
        .ready_players
        .extend([absent, absent]);
    age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
    let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
    let before_left = db.session_records.snapshot().active[0].players_left;
    let liveness = db.room_liveness_monotonic.write().await;
    for target_room in [Uuid::nil(), room.id] {
        let mut removal = Box::pin(db.remove_player_from_room(&target_room, &absent));
        assert!(
            matches!(
                futures_util::poll!(removal.as_mut()),
                std::task::Poll::Ready(Ok(None))
            ),
            "absent departure must not wait for liveness: {target_room}"
        );
    }
    assert!(
        matches!(liveness[&room.id], RoomLiveness::AgedFor(age) if age == std::time::Duration::from_secs(7200))
    );
    let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
    assert_eq!(after.last_activity, before.last_activity);
    assert_eq!(after.authority_player, before.authority_player);
    assert_eq!(after.lobby_state, before.lobby_state);
    assert_eq!(
        serde_json::to_value(&after.players).unwrap(),
        serde_json::to_value(&before.players).unwrap()
    );
    assert_eq!(
        after.ready_players,
        before
            .ready_players
            .iter()
            .copied()
            .filter(|id| *id != absent)
            .collect::<Vec<_>>(),
        "absent removal must prune stale readiness and retain current readiness"
    );
    assert_eq!(
        db.session_records.snapshot().active[0].players_left,
        before_left
    );
    assert!(
        db.rooms.try_write().is_ok(),
        "no room lock may remain after a no-op"
    );
}

/// #636: a real departure keeps membership, clocks and accounting atomic.
#[tokio::test(start_paused = true)]
async fn player_removal_waits_for_liveness_before_commit_and_survives_cancellation() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "removal-commit", "COMMIT")
        .await
        .unwrap();
    let creator = *room.players.keys().next().unwrap();
    let peer = member("remaining peer");
    assert!(db.add_player_to_room(&room.id, peer.clone()).await.unwrap());
    assert!(db.transition_room_to_lobby(&room.id).await.unwrap());
    db.toggle_player_ready(&room.id, &creator)
        .await
        .unwrap()
        .unwrap();
    assert!(db
        .update_room_authority(&room.id, Some(creator))
        .await
        .unwrap());
    age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
    let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
    let before_left = db.session_records.snapshot().active[0].players_left;
    let liveness = db.room_liveness_monotonic.write().await;
    let mut removal = Box::pin(db.remove_player_from_room(&room.id, &creator));
    assert!(futures_util::poll!(removal.as_mut()).is_pending());
    drop(removal);
    assert!(
        matches!(liveness[&room.id], RoomLiveness::AgedFor(age) if age == std::time::Duration::from_secs(7200))
    );
    let canceled = db.get_room_by_id(&room.id).await.unwrap().unwrap();
    assert_eq!(canceled.last_activity, before.last_activity);
    assert_eq!(canceled.authority_player, before.authority_player);
    assert_eq!(canceled.ready_players, before.ready_players);
    assert_eq!(canceled.lobby_state, before.lobby_state);
    assert_eq!(
        serde_json::to_value(&canceled.players).unwrap(),
        serde_json::to_value(&before.players).unwrap()
    );
    assert_eq!(
        db.session_records.snapshot().active[0].players_left,
        before_left
    );
    let mut removal = Box::pin(db.remove_player_from_room(&room.id, &creator));
    assert!(futures_util::poll!(removal.as_mut()).is_pending());
    drop(liveness);
    let removed = removal.await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(&removed).unwrap(),
        serde_json::to_value(&before.players[&creator]).unwrap()
    );
    let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
    assert!(!after.players.contains_key(&creator));
    assert!(after.players.contains_key(&peer.id));
    assert!(!after.ready_players.contains(&creator));
    assert_eq!(after.authority_player, None);
    assert!(after.players.values().all(|player| !player.is_authority));
    assert!(after.last_activity > before.last_activity);
    assert!(matches!(
        db.room_liveness_monotonic.read().await[&room.id],
        RoomLiveness::Live(_)
    ));
    assert_eq!(
        db.session_records.snapshot().active[0].players_left,
        before_left + 1
    );
}

/// A departure must refresh `last_activity`: it is activity AND it starts
/// the empty-room clock, so a long-lived room that empties gets the full
/// `empty_room_timeout` window from the last departure (BUG-1 corollary B).
#[tokio::test]
async fn remove_player_from_room_refreshes_last_activity() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "activity_game", "ACT002")
        .await
        .expect("room creation should succeed");
    let creator = *room.players.keys().next().expect("creator present");
    age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;

    db.remove_player_from_room(&room.id, &creator)
        .await
        .expect("remove_player_from_room should not error");

    let after = db
        .get_room_by_id(&room.id)
        .await
        .expect("get_room_by_id should not error")
        .expect("room exists");
    assert!(
        is_fresh(after.last_activity),
        "a departure must refresh last_activity (starts the empty-room clock)"
    );
}

#[tokio::test]
async fn test_spectator_mutation_refreshes_room_activity_issue_241() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "activity_game", "ACT003")
        .await
        .expect("room creation should succeed");
    let spectator = spectator("Watcher");

    age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
    assert!(db
        .add_spectator_to_room(&room.id, spectator.clone())
        .await
        .expect("spectator join should not error"));
    let joined = db
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup should not error")
        .expect("room exists");
    assert!(
        is_fresh(joined.last_activity),
        "spectator join must refresh room activity"
    );

    age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
    db.remove_spectator_from_room(&room.id, &spectator.id)
        .await
        .expect("spectator detach should not error")
        .expect("spectator should be removed");
    let detached = db
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup should not error")
        .expect("room exists");
    assert!(
        is_fresh(detached.last_activity),
        "spectator detach must refresh the empty-room clock"
    );
}

/// A connected spectator is a live room occupant. Neither GC sweep may
/// delete the room merely because its seated-player set is empty; once the
/// spectator leaves, the normal empty-room clock applies again.
#[tokio::test]
async fn test_room_cleanup_with_spectator_preserves_then_reaps_after_detach_issue_241() {
    #[derive(Clone, Copy)]
    enum Sweep {
        Empty,
        Expired,
    }

    for sweep in [Sweep::Empty, Sweep::Expired] {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "spectator_gc", "SPGC01")
            .await
            .expect("room creation should succeed");
        let creator = *room.players.keys().next().expect("creator present");
        let spectator = spectator("Watcher");
        assert!(db
            .add_spectator_to_room(&room.id, spectator.clone())
            .await
            .expect("spectator join should not error"));
        db.remove_player_from_room(&room.id, &creator)
            .await
            .expect("player departure should not error");
        let occupied_age = match sweep {
            Sweep::Empty => jiff::SignedDuration::from_hours(2),
            Sweep::Expired => jiff::SignedDuration::from_mins(10),
        };
        age_room(&db, &room.id, occupied_age).await;

        match sweep {
            Sweep::Empty => {
                let deleted = db
                    .cleanup_empty_rooms(jiff::SignedDuration::from_secs(300), &HashSet::new())
                    .await
                    .expect("empty cleanup should not error");
                assert!(deleted.is_empty(), "spectator-occupied room was deleted");
            }
            Sweep::Expired => {
                let outcome = db
                    .cleanup_expired_rooms(
                        jiff::SignedDuration::from_secs(300),
                        jiff::SignedDuration::from_secs(3600),
                        &HashSet::new(),
                    )
                    .await
                    .expect("expired cleanup should not error");
                assert!(
                    outcome.is_empty(),
                    "spectator-occupied room was classified as expired"
                );
            }
        }

        assert!(
            db.get_room_by_id(&room.id)
                .await
                .expect("room lookup should not error")
                .is_some(),
            "connected spectator must keep the room durable"
        );

        db.remove_spectator_from_room(&room.id, &spectator.id)
            .await
            .expect("spectator detach should not error")
            .expect("spectator should be removed");
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        match sweep {
            Sweep::Empty => {
                let deleted = db
                    .cleanup_empty_rooms(jiff::SignedDuration::from_secs(300), &HashSet::new())
                    .await
                    .expect("post-detach empty cleanup should not error");
                assert_eq!(deleted, vec![room.id]);
            }
            Sweep::Expired => {
                let outcome = db
                    .cleanup_expired_rooms(
                        jiff::SignedDuration::from_secs(300),
                        jiff::SignedDuration::from_secs(3600),
                        &HashSet::new(),
                    )
                    .await
                    .expect("post-detach expired cleanup should not error");
                assert_eq!(outcome.empty_rooms_cleaned, 1);
                assert_eq!(outcome.inactive_rooms_cleaned, 0);
            }
        }
    }
}

#[tokio::test]
async fn test_expired_cleanup_reaps_inactive_spectator_room_issue_241() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "spectator_gc", "SPGC02")
        .await
        .expect("room creation should succeed");
    let spectator = spectator("Inactive Watcher");
    assert!(db
        .add_spectator_to_room(&room.id, spectator)
        .await
        .expect("spectator join should not error"));
    age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;

    let outcome = db
        .cleanup_expired_rooms(
            jiff::SignedDuration::from_secs(300),
            jiff::SignedDuration::from_secs(3600),
            &HashSet::new(),
        )
        .await
        .expect("expired cleanup should not error");

    assert_eq!(outcome.empty_rooms_cleaned, 0);
    assert_eq!(outcome.inactive_rooms_cleaned, 1);
    assert!(db
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup should not error")
        .is_none());
}

/// Both GC sweeps must spare a stale empty room whose id is `protected`
/// (it still holds a valid reconnection record), and must delete it when
/// unprotected. Data-driven over the two sweeps × {protected, not}.
#[tokio::test]
async fn cleanup_sweeps_spare_reconnection_protected_rooms() {
    enum Sweep {
        Empty,
        Expired,
    }
    let cases = [
        (Sweep::Empty, true, true),
        (Sweep::Empty, false, false),
        (Sweep::Expired, true, true),
        (Sweep::Expired, false, false),
    ];

    for (sweep, protect, expect_survives) in cases {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "gc_game", "GC0001")
            .await
            .expect("room creation should succeed");
        let creator = *room.players.keys().next().expect("creator present");
        db.remove_player_from_room(&room.id, &creator)
            .await
            .expect("remove should not error");
        // Age past both the 300s empty and 3600s inactive timeouts.
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;

        let mut protected = HashSet::new();
        if protect {
            protected.insert(room.id);
        }

        match sweep {
            Sweep::Empty => {
                db.cleanup_empty_rooms(jiff::SignedDuration::from_secs(300), &protected)
                    .await
                    .expect("cleanup_empty_rooms should not error");
            }
            Sweep::Expired => {
                db.cleanup_expired_rooms(
                    jiff::SignedDuration::from_secs(300),
                    jiff::SignedDuration::from_secs(3600),
                    &protected,
                )
                .await
                .expect("cleanup_expired_rooms should not error");
            }
        }

        let survives = db
            .get_room_by_id(&room.id)
            .await
            .expect("get_room_by_id should not error")
            .is_some();
        assert_eq!(
            survives, expect_survives,
            "protect={protect}: a reconnection-protected room must survive GC"
        );
    }
}

/// A wall-clock step (NTP correction, manual clock change, host
/// suspend/resume) must not reap an occupied room whose members are
/// monotonic-fresh. The stale-looking wall stamp is exactly what every
/// member's continued activity leaves behind after the step: production
/// refreshes both stamps in lockstep, so only the monotonic one can decide
/// liveness. Pinned for both sweeps.
#[tokio::test]
async fn wall_clock_step_cannot_reap_monotonic_fresh_occupied_room() {
    for empty_only in [false, true] {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "wall_step", "WSTEP01")
            .await
            .expect("room creation should succeed");
        // Emulate genuine idleness first (both stamps rewind), then real
        // ongoing activity after a forward wall step (only the monotonic
        // stamp returns to fresh).
        db.backdate_room_activity_for_test(&room.id, jiff::SignedDuration::from_hours(2))
            .await;
        db.refresh_room_monotonic_liveness_for_test(&room.id).await;

        if empty_only {
            let deleted = db
                .cleanup_empty_rooms(jiff::SignedDuration::from_secs(300), &HashSet::new())
                .await
                .expect("cleanup_empty_rooms should not error");
            assert!(
                deleted.is_empty(),
                "a wall-clock step must not delete a monotonic-fresh room"
            );
        } else {
            let outcome = db
                .cleanup_expired_rooms(
                    jiff::SignedDuration::from_secs(300),
                    jiff::SignedDuration::from_secs(3600),
                    &HashSet::new(),
                )
                .await
                .expect("cleanup_expired_rooms should not error");
            assert!(
                outcome.is_empty(),
                "a wall-clock step must not classify a monotonic-fresh room as inactive"
            );
        }
        assert!(db.get_room_by_id(&room.id).await.expect("lookup").is_some());
    }
}

/// The inverse contract: genuinely idle rooms are reaped by elapsed
/// monotonic time even though their wall-clock stamps look fresh, which is
/// exactly the state a backward wall-clock step (or suspended host clock)
/// produces.
#[tokio::test(start_paused = true)]
async fn monotonic_idle_rooms_are_reaped_despite_fresh_wall_stamps() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "mono_reap", "MREAP01")
        .await
        .expect("room creation should succeed");
    let creator = *room.players.keys().next().expect("creator present");
    db.remove_player_from_room(&room.id, &creator)
        .await
        .expect("departure should not error");

    tokio::time::advance(std::time::Duration::from_secs(7200)).await;

    let deleted = db
        .cleanup_empty_rooms(jiff::SignedDuration::from_secs(300), &HashSet::new())
        .await
        .expect("cleanup_empty_rooms should not error");
    assert_eq!(
        deleted,
        vec![room.id],
        "monotonic-idle empty rooms must be reclaimed"
    );
    assert!(db.get_room_by_id(&room.id).await.expect("lookup").is_none());

    let second = create_test_room(&db, "mono_reap", "MREAP02")
        .await
        .expect("second room creation should succeed");
    tokio::time::advance(std::time::Duration::from_secs(7200)).await;
    let outcome = db
        .cleanup_expired_rooms(
            jiff::SignedDuration::from_secs(300),
            jiff::SignedDuration::from_secs(3600),
            &HashSet::new(),
        )
        .await
        .expect("cleanup_expired_rooms should not error");
    assert_eq!(
        outcome.inactive_rooms_cleaned, 1,
        "monotonic-idle occupied rooms must be classified inactive"
    );
    assert!(
        db.get_room_by_id(&second.id)
            .await
            .expect("lookup")
            .is_none(),
        "an occupied room past its monotonic inactivity timeout is reaped"
    );
}

/// Every activity path that refreshes the wall record must move the
/// monotonic GC stamp too; otherwise a room could look active on the wall
/// clock yet be reaped mid-game.
#[tokio::test(start_paused = true)]
async fn every_activity_path_refreshes_monotonic_liveness() {
    const INACTIVE_TIMEOUT: jiff::SignedDuration = jiff::SignedDuration::from_secs(60);

    // A fresh monotonic stamp survives cleanup with no elapsed time; a
    // stale one (activity path failed to refresh) is reaped immediately.
    async fn survives_cleanup(db: &InMemoryDatabase) -> bool {
        let outcome = db
            .cleanup_expired_rooms(
                jiff::SignedDuration::from_secs(300),
                INACTIVE_TIMEOUT,
                &HashSet::new(),
            )
            .await
            .expect("cleanup should not error");
        outcome.is_empty()
    }

    // Baseline: with no activity after aging, the room does NOT survive.
    {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "parity", "PAR0001")
            .await
            .expect("room creation should succeed");
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        assert!(
            !survives_cleanup(&db).await,
            "aged room without activity must be reaped"
        );
    }

    // Joining a player after aging keeps the room alive.
    {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "parity", "PAR0002")
            .await
            .expect("room creation should succeed");
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        let joined = crate::protocol::PlayerInfo {
            id: Uuid::new_v4(),
            name: "Joiner".to_string(),
            is_authority: false,
            is_ready: false,
            connected_at: Some(jiff::Timestamp::now()),
            connection_info: None,
            epoch: None,
            seq: None,
            sender_index: None,
            region_id: "us-east-1".to_string(),
            game_data_codecs: None,
            game_data_format: None,
        };
        assert!(db
            .add_player_to_room(&room.id, joined)
            .await
            .expect("join should not error"));
        assert!(
            survives_cleanup(&db).await,
            "player join must refresh the monotonic GC stamp"
        );
    }

    // A spectator join after aging keeps the room alive...
    {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "parity", "PAR0003")
            .await
            .expect("room creation should succeed");
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        let watcher = spectator("Watcher");
        let watcher_id = watcher.id;
        assert!(db
            .add_spectator_to_room(&room.id, watcher)
            .await
            .expect("spectator join should not error"));
        assert!(
            survives_cleanup(&db).await,
            "spectator join must refresh the monotonic GC stamp"
        );

        // ...and its detach starts a fresh empty-room window rather than
        // inheriting whatever age the room had before the join.
        db.remove_player_from_room(
            &room.id,
            room.players.keys().next().expect("creator present"),
        )
        .await
        .expect("creator departure should not error");
        let detached = db
            .remove_spectator_from_room(&room.id, &watcher_id)
            .await
            .expect("spectator detach should not error");
        assert!(detached.is_some(), "spectator must be removable");
        tokio::time::advance(std::time::Duration::from_secs(299)).await;
        let deleted = db
            .cleanup_empty_rooms(jiff::SignedDuration::from_secs(300), &HashSet::new())
            .await
            .expect("empty cleanup should not error");
        assert!(
            deleted.is_empty(),
            "spectator detach must start a fresh monotonic empty-room window"
        );
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        let deleted = db
            .cleanup_empty_rooms(jiff::SignedDuration::from_secs(300), &HashSet::new())
            .await
            .expect("empty cleanup should not error");
        assert_eq!(
            deleted,
            vec![room.id],
            "the empty-room window opened by the detach must eventually close"
        );
    }

    // Explicit activity refreshes keep the room alive.
    {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "parity", "PAR0004")
            .await
            .expect("room creation should succeed");
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        db.update_room_activity(&room.id)
            .await
            .expect("activity update should not error");
        assert!(
            survives_cleanup(&db).await,
            "update_room_activity must refresh the monotonic GC stamp"
        );
    }
}

/// #1306: cancellation at the second lock must leave the room untouched.
#[tokio::test]
async fn cancelled_state_change_cannot_separate_room_and_expiry_commit() {
    for finalize in [false, true] {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "activity", "CANCEL").await.unwrap();
        let member = *room.players.keys().next().unwrap();
        db.transition_room_to_lobby(&room.id).await.unwrap();
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        let expected = FinalizeRoomGameExpectation::from_room(&before);
        let liveness = db.room_liveness_monotonic.write().await;
        {
            let change = async {
                if finalize {
                    db.finalize_room_game(&room.id, &expected).await.unwrap();
                } else {
                    db.toggle_player_ready(&room.id, &member).await.unwrap();
                }
            };
            let mut change = std::pin::pin!(change);
            assert!(futures_util::poll!(change.as_mut()).is_pending());
            assert!(
                db.rooms.try_read().is_err(),
                "transition holds the first lock"
            );
        }
        let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(after.last_activity, before.last_activity);
        assert_eq!(after.lobby_state, before.lobby_state);
        assert_eq!(after.ready_players, before.ready_players);
        assert_eq!(
            after.players[&member].is_ready,
            before.players[&member].is_ready
        );
        assert_eq!(after.game_finalized_at, before.game_finalized_at);
        assert!(matches!(liveness[&room.id], RoomLiveness::AgedFor(_)));
    }
}

/// #826: refused authority requests do not need the room-liveness write lock.
#[tokio::test]
async fn refused_authority_requests_do_not_wait_for_room_liveness() {
    for denial in [
        AuthorityDenial::NotSupported,
        AuthorityDenial::AlreadyHeld,
        AuthorityDenial::NotAMember,
        AuthorityDenial::NotHeld,
        AuthorityDenial::RoomNotFound,
    ] {
        let db = InMemoryDatabase::new();
        let member = Uuid::from_u128(1);
        let room = db
            .create_room(
                "refusal-lock".into(),
                None,
                4,
                denial != AuthorityDenial::NotSupported,
                member,
                "relay".into(),
                "test".into(),
                None,
            )
            .await
            .unwrap();
        if denial == AuthorityDenial::NotHeld {
            db.request_room_authority(&room.id, &member, false)
                .await
                .unwrap();
        }
        let room_id = if denial == AuthorityDenial::RoomNotFound {
            Uuid::nil()
        } else {
            room.id
        };
        let player = if denial == AuthorityDenial::NotAMember {
            Uuid::nil()
        } else {
            member
        };
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        let liveness = db.room_liveness_monotonic.read().await;
        let mut request = Box::pin(db.request_room_authority(
            &room_id,
            &player,
            denial != AuthorityDenial::NotHeld,
        ));
        let result = futures_util::poll!(&mut request);
        assert!(
            matches!(result, std::task::Poll::Ready(Ok(AuthorityOutcome::Denied(actual))) if actual == denial),
            "refusal {denial:?} waited for an unrelated liveness reader: {result:?}"
        );
        drop(request);
        drop(liveness);
        let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(after.authority_player, before.authority_player);
        assert_eq!(after.last_activity, before.last_activity);
    }
}

/// #826: an accepted role change waits for both writes before mutating storage.
#[tokio::test]
async fn canceled_authority_changes_waiting_for_liveness_preserve_storage() {
    for become_authority in [false, true] {
        let db = InMemoryDatabase::new();
        let member = Uuid::from_u128(1);
        let room = db
            .create_room(
                "authority-commit-lock".into(),
                None,
                4,
                true,
                member,
                "relay".into(),
                "test".into(),
                None,
            )
            .await
            .unwrap();
        if become_authority {
            db.request_room_authority(&room.id, &member, false)
                .await
                .unwrap();
        }
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        let liveness = db.room_liveness_monotonic.read().await;
        let mut request = Box::pin(db.request_room_authority(&room.id, &member, become_authority));
        assert!(futures_util::poll!(&mut request).is_pending());
        drop(request);
        let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(after.authority_player, before.authority_player);
        assert_eq!(after.last_activity, before.last_activity);
        drop(liveness);
        assert_eq!(
            db.request_room_authority(&room.id, &member, become_authority)
                .await
                .unwrap(),
            AuthorityOutcome::Granted
        );
        let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(after.authority_player, become_authority.then_some(member));
        assert_eq!(after.players[&member].is_authority, become_authority);
    }
}

/// #1306: no-op and refused transitions must not extend either clock.
#[tokio::test(start_paused = true)]
async fn refused_room_state_changes_preserve_expiry_clocks() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "activity", "REFUSE").await.unwrap();
    let member = *room.players.keys().next().unwrap();
    db.transition_room_to_lobby(&room.id).await.unwrap();
    db.update_room_authority(&room.id, Some(member))
        .await
        .unwrap();
    let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
    let expected = FinalizeRoomGameExpectation::from_room(&before);
    for finalized in [false, true] {
        if finalized {
            assert_eq!(
                db.finalize_room_game(&room.id, &expected).await.unwrap(),
                FinalizeRoomGameOutcome::Finalized
            );
        }
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        db.transition_room_to_lobby(&room.id).await.unwrap();
        assert!(db
            .update_room_authority(&room.id, Some(member))
            .await
            .unwrap());
        assert!(!db
            .update_room_authority(&room.id, Some(Uuid::nil()))
            .await
            .unwrap());
        assert_eq!(
            db.request_room_authority(&room.id, &member, true)
                .await
                .unwrap(),
            AuthorityOutcome::Denied(AuthorityDenial::AlreadyHeld)
        );
        assert_eq!(
            db.request_room_authority(&room.id, &Uuid::nil(), false)
                .await
                .unwrap(),
            AuthorityOutcome::Denied(AuthorityDenial::NotAMember)
        );
        assert!(db
            .toggle_player_ready(&room.id, &Uuid::nil())
            .await
            .unwrap()
            .is_none());
        if finalized {
            assert!(db
                .toggle_player_ready(&room.id, &member)
                .await
                .unwrap()
                .is_none());
        }
        let mut changed = expected.clone();
        changed.members.clear();
        assert_eq!(
            db.finalize_room_game(&room.id, &changed).await.unwrap(),
            if finalized {
                FinalizeRoomGameOutcome::AlreadyFinalized
            } else {
                FinalizeRoomGameOutcome::SnapshotChanged
            }
        );
        assert_eq!(
            db.get_room_by_id(&room.id)
                .await
                .unwrap()
                .unwrap()
                .last_activity,
            before.last_activity
        );
        assert!(
            matches!(db.room_liveness_monotonic.read().await[&room.id], RoomLiveness::AgedFor(age) if age == std::time::Duration::from_secs(7200))
        );
    }
    let cleanup = db
        .cleanup_expired_rooms(
            jiff::SignedDuration::from_secs(300),
            jiff::SignedDuration::from_hours(1),
            &HashSet::new(),
        )
        .await
        .unwrap();
    assert_eq!(cleanup.inactive_rooms_cleaned, 1);
}

/// #1306: each state transition starts a full, finite expiry window.
#[tokio::test(start_paused = true)]
async fn room_state_changes_refresh_both_expiry_clocks() {
    for operation in [
        "lobby",
        "ready",
        "authority",
        "request",
        "release",
        "finalize",
    ] {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "activity", "ACTIVE").await.unwrap();
        let member = *room.players.keys().next().unwrap();
        db.transition_room_to_lobby(&room.id).await.unwrap();
        if operation == "lobby" {
            db.rooms
                .write()
                .await
                .get_mut(&room.id)
                .unwrap()
                .lobby_state = crate::protocol::LobbyState::Waiting;
        }
        db.update_room_authority(&room.id, None).await.unwrap();
        if operation == "release" {
            db.update_room_authority(&room.id, Some(member))
                .await
                .unwrap();
        }
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        match operation {
            "lobby" => assert!(db.transition_room_to_lobby(&room.id).await.unwrap()),
            "ready" => assert!(db
                .toggle_player_ready(&room.id, &member)
                .await
                .unwrap()
                .is_some()),
            "authority" => assert!(db
                .update_room_authority(&room.id, Some(member))
                .await
                .unwrap()),
            "request" | "release" => assert_eq!(
                db.request_room_authority(&room.id, &member, operation == "request")
                    .await
                    .unwrap(),
                AuthorityOutcome::Granted,
            ),
            "finalize" => assert_eq!(
                db.finalize_room_game(&room.id, &FinalizeRoomGameExpectation::from_room(&before))
                    .await
                    .unwrap(),
                FinalizeRoomGameOutcome::Finalized,
            ),
            _ => unreachable!(),
        }
        let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert!(
            after.last_activity > before.last_activity,
            "{operation}: wall clock"
        );
        let cleanup = db
            .cleanup_expired_rooms(
                jiff::SignedDuration::from_secs(300),
                jiff::SignedDuration::from_hours(1),
                &HashSet::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            cleanup.inactive_rooms_cleaned, 0,
            "{operation}: monotonic clock"
        );
        tokio::time::advance(std::time::Duration::from_secs(3601)).await;
        let cleanup = db
            .cleanup_expired_rooms(
                jiff::SignedDuration::from_secs(300),
                jiff::SignedDuration::from_hours(1),
                &HashSet::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            cleanup.inactive_rooms_cleaned, 1,
            "{operation}: renewed window expires"
        );
    }
}

#[tokio::test]
async fn test_create_room_same_code_different_game_allowed() {
    let db = InMemoryDatabase::new();

    let room1 = create_test_room(&db, "game1", "TEST01")
        .await
        .expect("room creation for game1 should succeed");

    let room2 = create_test_room(&db, "game2", "TEST01")
        .await
        .expect("room creation for game2 with same code should succeed");

    assert_ne!(
        room1.id, room2.id,
        "rooms for different games must have different IDs"
    );
    assert_eq!(room1.code, room2.code);
    assert_ne!(room1.game_name, room2.game_name);
}

#[tokio::test]
async fn test_create_room_concurrent_unique_ids() {
    let db = Arc::new(InMemoryDatabase::new());
    let task_count = 50;
    let barrier = Arc::new(tokio::sync::Barrier::new(task_count));

    let mut handles = Vec::with_capacity(task_count);
    for i in 0..task_count {
        let db = Arc::clone(&db);
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            let room_code = format!("CONC{i:03}");
            db.create_room(
                "concurrent_game".to_string(),
                Some(room_code),
                4,
                true,
                Uuid::new_v4(),
                "relay".to_string(),
                "us-east-1".to_string(),
                None,
            )
            .await
        }));
    }

    let mut ids = HashSet::new();
    for handle in handles {
        let room = handle
            .await
            .expect("task should not panic")
            .expect("room creation should succeed");
        ids.insert(room.id);
    }

    assert_eq!(
        ids.len(),
        task_count,
        "all {task_count} concurrently created rooms must have unique IDs"
    );
}

#[tokio::test]
async fn test_create_room_concurrent_same_code_only_one_succeeds() {
    let db = Arc::new(InMemoryDatabase::new());
    let task_count = 10;
    let barrier = Arc::new(tokio::sync::Barrier::new(task_count));

    let mut handles = Vec::with_capacity(task_count);
    for _ in 0..task_count {
        let db = Arc::clone(&db);
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            db.create_room(
                "game1".to_string(),
                Some("RACE01".to_string()),
                4,
                true,
                Uuid::new_v4(),
                "relay".to_string(),
                "us-east-1".to_string(),
                None,
            )
            .await
        }));
    }

    let mut successes = 0usize;
    let mut failures = 0usize;
    for handle in handles {
        match handle.await.expect("task should not panic") {
            Ok(_) => successes += 1,
            Err(e) => {
                assert!(
                    e.to_string().contains("already exists"),
                    "failure reason should be 'already exists', got: {e}"
                );
                failures += 1;
            }
        }
    }

    assert_eq!(successes, 1, "exactly one task should win the race");
    assert_eq!(
        failures,
        task_count - 1,
        "all other tasks should fail with 'already exists'"
    );

    // Verify only one room exists in the database for this game+code
    let room = db
        .get_room("game1", "RACE01")
        .await
        .expect("get_room should not error")
        .expect("the winning room should be findable");
    assert_eq!(room.code, "RACE01");
}

#[tokio::test]
async fn test_create_room_atomic_consistency() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "atomic_game", "ATOM01")
        .await
        .expect("room creation should succeed");

    // Lookup via room ID
    let by_id = db
        .get_room_by_id(&room.id)
        .await
        .expect("get_room_by_id should not error")
        .expect("room should be in the rooms map");

    // Lookup via game name + room code
    let by_code = db
        .get_room("atomic_game", "ATOM01")
        .await
        .expect("get_room should not error")
        .expect("room should be in the room_codes map");

    assert_eq!(by_id.id, room.id);
    assert_eq!(by_code.id, room.id);
    assert_eq!(
        by_id.id, by_code.id,
        "both lookups must resolve to the same room"
    );
}

#[tokio::test]
async fn test_room_lookup_serializes_with_publication_deletion_and_code_reuse() {
    let db = InMemoryDatabase::new();
    let room_guard = db.rooms.read().await;
    let creation = create_test_room(&db, "lookup_game", "CREATE");
    tokio::pin!(creation);
    assert!(futures_util::poll!(&mut creation).is_pending());
    let lookup = db.get_room("lookup_game", "CREATE");
    tokio::pin!(lookup);
    assert!(futures_util::poll!(&mut lookup).is_pending());
    drop(room_guard);
    let created = creation.await.unwrap();
    let observed = lookup.await.unwrap().unwrap();
    assert_eq!(observed.id, created.id);
    assert_eq!(observed.code, created.code);
    assert_eq!(observed.region_id, created.region_id);
    let pending = db
        .create_pending_room_classified(
            "lookup_game".to_string(),
            Some("LOOKUP".to_string()),
            2,
            true,
            Uuid::new_v4(),
            "auto".to_string(),
            "region-a".to_string(),
            Some(Uuid::new_v4()),
            None,
        )
        .await
        .unwrap();
    let publication_guard = db.room_publication.write().await;
    let lookup = db.get_room("lookup_game", "LOOKUP");
    tokio::pin!(lookup);
    assert!(futures_util::poll!(&mut lookup).is_pending());
    let publication = db.publish_room(&pending.id);
    tokio::pin!(publication);
    assert!(futures_util::poll!(&mut publication).is_pending());
    drop(publication_guard);
    assert!(lookup.await.unwrap().is_none());
    publication.await.unwrap();
    assert_eq!(
        db.get_room("lookup_game", "LOOKUP")
            .await
            .unwrap()
            .unwrap()
            .id,
        pending.id
    );

    let room_guard = db.rooms.read().await;
    let deletion = db.delete_room(&pending.id);
    tokio::pin!(deletion);
    assert!(futures_util::poll!(&mut deletion).is_pending());
    let lookup = db.get_room("lookup_game", "LOOKUP");
    tokio::pin!(lookup);
    assert!(futures_util::poll!(&mut lookup).is_pending());
    drop(room_guard);
    assert!(deletion.await.unwrap());
    assert!(lookup.await.unwrap().is_none());

    let replacement = create_test_room(&db, "lookup_game", "LOOKUP")
        .await
        .unwrap();
    let room_guard = db.rooms.read().await;
    let rotation = db.update_room_code(&replacement.id, "ROTATE".to_string());
    tokio::pin!(rotation);
    assert!(futures_util::poll!(&mut rotation).is_pending());
    let lookup = db.get_room("lookup_game", "LOOKUP");
    tokio::pin!(lookup);
    assert!(futures_util::poll!(&mut lookup).is_pending());
    drop(room_guard);
    rotation.await.unwrap();
    assert!(lookup.await.unwrap().is_none());
    let observed = db.get_room("lookup_game", "ROTATE").await.unwrap().unwrap();
    assert_eq!(observed.id, replacement.id);
    assert_ne!(observed.id, pending.id);
    assert_eq!(observed.code, "ROTATE");
}

#[tokio::test]
async fn test_delete_room_frees_room_code() {
    let db = InMemoryDatabase::new();

    let room = create_test_room(&db, "reuse_game", "REUSE1")
        .await
        .expect("initial room creation should succeed");

    let deleted = db
        .delete_room(&room.id)
        .await
        .expect("delete_room should not error");
    assert!(
        deleted,
        "delete_room should return true for an existing room"
    );

    // The room code is now free; re-creating with the same code should work.
    let room2 = create_test_room(&db, "reuse_game", "REUSE1")
        .await
        .expect("re-creating room with freed code should succeed");

    assert_ne!(
        room.id, room2.id,
        "the new room must have a different ID than the deleted one"
    );
    assert_eq!(room2.code, "REUSE1");
}

#[tokio::test]
async fn test_create_room_preserves_all_fields() {
    let db = InMemoryDatabase::new();
    let creator_id = Uuid::new_v4();
    let app_id = Uuid::new_v4();

    let room = db
        .create_room(
            "my_game".to_string(),
            Some("FIELD1".to_string()),
            8,
            true,
            creator_id,
            "webrtc".to_string(),
            "eu-west-1".to_string(),
            Some(app_id),
        )
        .await
        .expect("room creation should succeed");

    assert_eq!(room.game_name, "my_game");
    assert_eq!(room.code, "FIELD1");
    assert_eq!(room.max_players, 8);
    assert!(room.supports_authority);
    assert_eq!(room.relay_type, "webrtc");
    assert_eq!(room.region_id, "eu-west-1");
    assert_eq!(room.application_id, Some(app_id));

    // Creator should be in the players map
    assert!(
        room.players.contains_key(&creator_id),
        "creator must appear in the players map"
    );
    let creator = &room.players[&creator_id];
    assert_eq!(creator.id, creator_id);
    assert!(
        creator.is_authority,
        "creator should be marked as authority when supports_authority is true"
    );

    // Authority player should be set to creator
    assert_eq!(room.authority_player, Some(creator_id));
}

#[tokio::test]
async fn test_create_room_without_authority_creator_flag_matches_authority_player() {
    // In a `supports_authority: false` room nobody holds authority:
    // `authority_player` is `None` and the creator's stored `is_authority`
    // must mirror it. (It previously seeded `true`, contradicting every
    // surface derived from `authority_player`.)
    let db = InMemoryDatabase::new();
    let creator_id = Uuid::new_v4();

    let room = db
        .create_room(
            "no_auth_game".to_string(),
            Some("NOAUT1".to_string()),
            4,
            false,
            creator_id,
            "relay".to_string(),
            "us-east-1".to_string(),
            None,
        )
        .await
        .expect("room creation should succeed");

    assert!(!room.supports_authority);
    assert_eq!(
        room.authority_player, None,
        "an authority-less room elects no authority player"
    );
    let creator = &room.players[&creator_id];
    assert!(
        !creator.is_authority,
        "the creator's stored flag must mirror authority_player (None)"
    );
}

// #1300: no mutation must not be reported as a successful toggle.
#[tokio::test]
async fn ready_toggle_refuses_absent_members_without_changing_room() {
    let database = InMemoryDatabase::new();
    let room = create_test_room(&database, "ready-member", "MEMBER")
        .await
        .unwrap();
    database.transition_room_to_lobby(&room.id).await.unwrap();
    let creator = *room.players.keys().next().unwrap();
    assert!(
        database
            .toggle_player_ready(&room.id, &creator)
            .await
            .unwrap()
            .unwrap()
            .2
    );
    let before = database.get_room_by_id(&room.id).await.unwrap().unwrap();
    assert!(database
        .toggle_player_ready(&room.id, &Uuid::new_v4())
        .await
        .unwrap()
        .is_none());
    let after = database.get_room_by_id(&room.id).await.unwrap().unwrap();
    assert_eq!(before.ready_players, after.ready_players);
    assert_eq!(before.authority_player, after.authority_player);
    assert_eq!(before.last_activity, after.last_activity);
    assert_eq!(
        serde_json::to_value(&before.players).unwrap(),
        serde_json::to_value(&after.players).unwrap()
    );
    assert!(
        !database
            .toggle_player_ready(&room.id, &creator)
            .await
            .unwrap()
            .unwrap()
            .2
    );
    assert!(database
        .toggle_player_ready(&Uuid::new_v4(), &creator)
        .await
        .unwrap()
        .is_none());
}

/// #1558: a readiness commit must exclude cleanup and membership invalidation.
#[tokio::test]
async fn readiness_storage_lease_blocks_room_invalidation_until_commit() {
    for operation in ["delete", "remove", "finalize", "cleanup"] {
        let database = InMemoryDatabase::new();
        let room = create_test_room(&database, "ready-storage-lease", "LEASE1")
            .await
            .unwrap();
        let member = *room.players.keys().next().unwrap();
        assert!(database.transition_room_to_lobby(&room.id).await.unwrap());
        database
            .backdate_room_activity_for_test(&room.id, jiff::SignedDuration::from_hours(2))
            .await;
        let room = database.get_room_by_id(&room.id).await.unwrap().unwrap();
        let lease = database
            .lease_room_readiness(&room.id, &[member])
            .await
            .unwrap();
        assert_eq!(lease.lobby_state, Some(crate::protocol::LobbyState::Lobby));
        assert!(lease.members_present);
        let mut invalidation = Box::pin(async {
            match operation {
                "delete" => {
                    assert!(database.delete_room(&room.id).await.unwrap());
                }
                "remove" => {
                    assert!(database
                        .remove_player_from_room(&room.id, &member)
                        .await
                        .unwrap()
                        .is_some());
                }
                "finalize" => {
                    assert!(matches!(
                        database
                            .finalize_room_game(
                                &room.id,
                                &FinalizeRoomGameExpectation::from_room(&room)
                            )
                            .await
                            .unwrap(),
                        FinalizeRoomGameOutcome::Finalized
                    ));
                }
                "cleanup" => {
                    assert_eq!(
                        database
                            .cleanup_expired_rooms(
                                jiff::SignedDuration::from_mins(5),
                                jiff::SignedDuration::from_hours(1),
                                &HashSet::new()
                            )
                            .await
                            .unwrap()
                            .total_cleaned(),
                        1
                    );
                }
                _ => unreachable!(),
            }
        });
        assert!(
            futures_util::poll!(&mut invalidation).is_pending(),
            "{operation}: mutation must wait for the ready commit"
        );
        drop(lease);
        tokio::time::timeout(std::time::Duration::from_secs(1), invalidation)
            .await
            .unwrap();
        let invalid = database
            .lease_room_readiness(&room.id, &[member])
            .await
            .unwrap();
        assert!(
            invalid.lobby_state != Some(crate::protocol::LobbyState::Lobby)
                || !invalid.members_present
        );
    }
}

#[tokio::test]
async fn lobby_promotion_preserves_stored_room_readiness() {
    let database = InMemoryDatabase::new();
    let room = create_test_room(&database, "ready-promotion", "READY1")
        .await
        .expect("create room");
    let creator_id = *room.players.keys().next().expect("creator");
    {
        let mut rooms = database.rooms.write().await;
        assert!(rooms
            .get_mut(&room.id)
            .expect("stored room")
            .set_player_ready(&creator_id, true));
    }
    database
        .transition_room_to_lobby(&room.id)
        .await
        .expect("promote stored room");
    let mut snapshot = database
        .get_room_by_id(&room.id)
        .await
        .expect("read promoted room")
        .expect("room exists");
    assert_eq!(snapshot.lobby_state, crate::protocol::LobbyState::Lobby);
    assert_eq!(snapshot.ready_players, vec![creator_id]);
    assert!(snapshot.players[&creator_id].is_ready);
    assert!(snapshot.all_players_ready());
    assert!(snapshot.finalize_game());
    let started_at = snapshot.lobby_started_at;
    database
        .transition_room_to_lobby(&room.id)
        .await
        .expect("repeat promotion");
    let repeated = database
        .get_room_by_id(&room.id)
        .await
        .expect("read room again")
        .expect("room exists");
    assert_eq!(repeated.lobby_started_at, started_at);
    assert_eq!(repeated.ready_players, vec![creator_id]);
}

#[tokio::test]
async fn test_remove_player_from_room_prunes_ready_players() {
    // `finalize_room_game` force-populates `ready_players` with every
    // member; removing a player must prune its id so it cannot linger in
    // `RoomJoined` / `Reconnected` payloads while the room state and the
    // remaining members' readiness stay unchanged.
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "prune_game", "PRUNE1")
        .await
        .expect("room creation should succeed");
    let creator_id = *room
        .players
        .keys()
        .next()
        .expect("creator is in the players map");

    let member_id = Uuid::new_v4();
    let member = PlayerInfo {
        id: member_id,
        name: "Member".to_string(),
        is_authority: false,
        is_ready: false,
        connected_at: Some(jiff::Timestamp::now()),
        connection_info: None,
        epoch: None,
        seq: None,
        sender_index: None,
        region_id: "us-east-1".to_string(),
        game_data_codecs: None,
        game_data_format: None,
    };
    assert!(db
        .add_player_to_room(&room.id, member)
        .await
        .expect("add_player_to_room should not error"));

    let start_snapshot = db
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup should not error")
        .expect("room should exist");
    let expectation = FinalizeRoomGameExpectation::from_room(&start_snapshot);
    assert_eq!(
        db.finalize_room_game(&room.id, &expectation)
            .await
            .expect("finalize_room_game should not error"),
        FinalizeRoomGameOutcome::Finalized
    );
    assert_eq!(
        db.finalize_room_game(&room.id, &expectation)
            .await
            .expect("repeated finalize should be a normal CAS result"),
        FinalizeRoomGameOutcome::AlreadyFinalized
    );
    let finalized = db
        .get_room_by_id(&room.id)
        .await
        .expect("get_room_by_id should not error")
        .expect("room should exist");
    assert_eq!(
        finalized.lobby_state,
        crate::protocol::LobbyState::Finalized
    );
    assert!(
        finalized.ready_players.contains(&member_id),
        "finalize must populate ready_players with every member"
    );

    let removed = db
        .remove_player_from_room(&room.id, &member_id)
        .await
        .expect("remove_player_from_room should not error");
    assert!(removed.is_some(), "the member must be removed");

    let after = db
        .get_room_by_id(&room.id)
        .await
        .expect("get_room_by_id should not error")
        .expect("room should exist");
    assert!(
        !after.ready_players.contains(&member_id),
        "the departed player's id must be pruned from ready_players"
    );
    assert!(
        after.ready_players.contains(&creator_id),
        "remaining members keep their ready entries"
    );
    assert_eq!(
        after.lobby_state,
        crate::protocol::LobbyState::Finalized,
        "a departure never regresses the Finalized state"
    );
}

// --- Session records (issues #708, #763) ---

fn active_session_record(
    records: &crate::session_records::SessionRecords,
    room_id: &RoomId,
) -> crate::session_records::SessionRecord {
    records
        .snapshot()
        .active
        .into_iter()
        .find(|record| &record.room_id == room_id)
        .expect("active session record for the room")
}

/// Every storage seam (create, join, leave, spectator add/remove, delete)
/// must land exactly once on the session record, and a published room's
/// close must move the record to the completed ring with its reason.
#[tokio::test]
async fn session_records_track_the_storage_lifecycle_exactly_once() {
    let db = InMemoryDatabase::new();
    let records = db
        .session_records()
        .expect("in-memory backend tracks session records");

    let room = create_test_room(&db, "session_game", "SESS01")
        .await
        .expect("room creation should succeed");
    let creator = *room.players.keys().next().expect("creator present");

    let created = active_session_record(&records, &room.id);
    assert_eq!(created.room_id, room.id);
    assert_eq!(created.room_code, "SESS01");
    assert_eq!(created.game_name, "session_game");
    assert!(created.published, "create_room rows are born visible");
    assert_eq!(
        created.players_joined, 1,
        "the creator is the room's first membership"
    );
    assert_eq!(created.ended_at_ms, None);

    assert!(db
        .add_player_to_room(&room.id, member("Joiner"))
        .await
        .expect("add_player_to_room should not error"));
    let watcher = spectator("Watcher");
    assert!(db
        .add_spectator_to_room(&room.id, watcher.clone())
        .await
        .expect("add_spectator_to_room should not error"));
    let joined = active_session_record(&records, &room.id);
    assert_eq!(joined.players_joined, 2);
    assert_eq!(joined.spectators_joined, 1);
    assert_eq!(joined.players_left, 0);

    assert!(db
        .remove_player_from_room(&room.id, &creator)
        .await
        .expect("remove_player_from_room should not error")
        .is_some());
    assert!(db
        .remove_spectator_from_room(&room.id, &watcher.id)
        .await
        .expect("remove_spectator_from_room should not error")
        .is_some());
    let departed = active_session_record(&records, &room.id);
    assert_eq!(departed.players_left, 1);
    assert_eq!(departed.spectators_left, 1);

    assert!(db
        .delete_room(&room.id)
        .await
        .expect("delete_room should not error"));
    let snapshot = records.snapshot();
    assert_eq!(snapshot.active_count, 0);
    assert_eq!(snapshot.completed_count, 1);
    let completed = &snapshot.completed[0];
    assert_eq!(
        completed.close_reason,
        Some(crate::session_records::SessionCloseReason::Deleted)
    );
    assert!(completed.ended_at_ms.is_some());
    // Counters accumulate, they do not reset at close.
    assert_eq!(completed.players_joined, 2);
    assert_eq!(completed.players_left, 1);
}

/// A hidden pending room is recorded unpublished, code rotation keeps the
/// routable code current, publication flips visibility, and a pending
/// room deleted before publication leaves no completed record (no
/// directory ever saw it).
#[tokio::test]
async fn session_records_track_pending_publication_rotation_and_repair_deletion() {
    let db = InMemoryDatabase::new();
    let records = db
        .session_records()
        .expect("in-memory backend tracks session records");

    let pending = db
        .create_pending_room_classified(
            "pending_game".to_string(),
            Some("PEND01".to_string()),
            4,
            true,
            Uuid::new_v4(),
            "udp".to_string(),
            "region-a".to_string(),
            None,
            None,
        )
        .await
        .expect("pending room creation should succeed");
    let pending_record = active_session_record(&records, &pending.id);
    assert!(
        !pending_record.published,
        "a pending row is hidden until publication"
    );

    db.publish_room(&pending.id)
        .await
        .expect("publication should succeed");
    assert!(active_session_record(&records, &pending.id).published);

    db.update_room_code(&pending.id, "PEND02".to_string())
        .await
        .expect("code rotation should succeed");
    assert_eq!(
        active_session_record(&records, &pending.id).room_code,
        "PEND02",
        "the record must carry the currently routable code"
    );

    // A second hidden room abandoned by its creator and repaired by the
    // sweep never becomes a completed record.
    let aborted_creator = Uuid::new_v4();
    let aborted = db
        .create_pending_room_classified(
            "pending_game".to_string(),
            Some("PEND03".to_string()),
            4,
            true,
            aborted_creator,
            "udp".to_string(),
            "region-a".to_string(),
            None,
            None,
        )
        .await
        .expect("second pending room creation should succeed");
    db.abandon_room(&aborted.id, &aborted_creator)
        .await
        .expect("abandonment should succeed");
    assert!(db
        .delete_room_if_pending(&aborted.id)
        .await
        .expect("delete_room_if_pending should not error"));

    let snapshot = records.snapshot();
    assert_eq!(snapshot.active_count, 1, "only the published room remains");
    assert_eq!(
        snapshot.completed_count, 0,
        "an unpublished room leaves no completed record"
    );

    db.delete_room(&pending.id)
        .await
        .expect("delete_room should not error");
    assert_eq!(records.snapshot().completed_count, 1);
}

/// A room that gains or loses its application owner after creation must
/// keep the record current: the admission path claims the room's owner
/// at first claimed join (`record_room_application`), and rollback clears
/// it. A stale creation-time `None` would hide the session from its
/// owning application's directory (bugbot: session records miss later
/// app claims).
#[tokio::test]
async fn session_records_track_application_claims_after_creation() {
    let db = InMemoryDatabase::new();
    let records = db
        .session_records()
        .expect("in-memory backend tracks session records");

    let room = create_test_room(&db, "claim_game", "CLAM01")
        .await
        .expect("room creation should succeed");
    assert_eq!(
        active_session_record(&records, &room.id).application_id,
        None,
        "fixture rooms are created unowned"
    );

    let owner = Uuid::new_v4();
    db.set_room_application_id(&room.id, owner)
        .await
        .expect("claim should succeed");
    assert_eq!(
        active_session_record(&records, &room.id).application_id,
        Some(owner),
        "the record must follow the storage claim"
    );

    // A conditional clear that does not match the owner changes nothing.
    let impostor = Uuid::new_v4();
    assert!(!db
        .clear_room_application_id_if_matches(&room.id, impostor)
        .await
        .expect("conditional clear should not error"));
    assert_eq!(
        active_session_record(&records, &room.id).application_id,
        Some(owner),
        "a non-matching conditional clear must not touch the record"
    );

    // The matching conditional clear (the rollback path) does.
    assert!(db
        .clear_room_application_id_if_matches(&room.id, owner)
        .await
        .expect("conditional clear should not error"));
    assert_eq!(
        active_session_record(&records, &room.id).application_id,
        None,
        "the record must follow the storage clear"
    );

    // The unconditional clear stays consistent too.
    db.set_room_application_id(&room.id, owner)
        .await
        .expect("re-claim should succeed");
    db.clear_room_application_id(&room.id)
        .await
        .expect("unconditional clear should succeed");
    assert_eq!(
        active_session_record(&records, &room.id).application_id,
        None,
        "the record must follow the unconditional clear"
    );
}

/// The GC close reasons distinguish the cleanup path that removed the
/// room, so a directory can tell an expired session from an emptied one.
#[tokio::test]
async fn session_records_carry_cleanup_reasons_from_the_gc_paths() {
    for expected in [
        crate::session_records::SessionCloseReason::Empty,
        crate::session_records::SessionCloseReason::Expired,
    ] {
        let db = InMemoryDatabase::new();
        let records = db
            .session_records()
            .expect("in-memory backend tracks session records");
        let room = create_test_room(&db, "gc_game", "GCSE01")
            .await
            .expect("room creation should succeed");
        let creator = *room.players.keys().next().expect("creator present");
        db.remove_player_from_room(&room.id, &creator)
            .await
            .expect("removal should not error");
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;

        let empty_sweep = expected == crate::session_records::SessionCloseReason::Empty;
        if empty_sweep {
            let deleted = db
                .cleanup_empty_rooms(jiff::SignedDuration::from_secs(300), &HashSet::new())
                .await
                .expect("empty cleanup should not error");
            assert_eq!(deleted, vec![room.id]);
        } else {
            let outcome = db
                .cleanup_expired_rooms(
                    jiff::SignedDuration::from_secs(300),
                    jiff::SignedDuration::from_secs(3600),
                    &HashSet::new(),
                )
                .await
                .expect("expired cleanup should not error");
            assert_eq!(
                outcome.empty_rooms_cleaned + outcome.inactive_rooms_cleaned,
                1
            );
        }

        let snapshot = records.snapshot();
        assert_eq!(snapshot.completed_count, 1);
        assert_eq!(snapshot.completed[0].close_reason, Some(expected));
    }
}
/// Preserve surviving rows and indexes while reclaiming codes across both sweeps.
#[tokio::test]
async fn cleanup_extraction_preserves_protected_pending_and_live_room_indexes() {
    for expired in [false, true] {
        let db = InMemoryDatabase::new();
        let mut survivors = HashSet::new();
        let mut removed = HashSet::new();
        let mut protected = HashSet::new();
        let mut inputs = Vec::new();
        for index in 0..8 {
            let game = format!("cleanup-{index}");
            let room = create_test_room(&db, &game, "SHARED").await.unwrap();
            let creator = *room.players.keys().next().unwrap();
            if index != 1 && index != 6 {
                db.remove_player_from_room(&room.id, &creator)
                    .await
                    .unwrap();
            }
            if index == 2 {
                db.add_spectator_to_room(&room.id, spectator("watcher"))
                    .await
                    .unwrap();
            }
            if index == 3 {
                protected.insert(room.id);
            }
            if index == 4 {
                db.room_publication.write().await.insert(
                    room.id,
                    PendingRoomState::Creating {
                        creator_id: creator,
                        owner: None,
                        accounting: None,
                    },
                );
            }
            if index != 5 {
                age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
            }
            let should_remove = matches!(index, 0 | 7) || (expired && matches!(index, 1 | 2 | 6));
            if should_remove {
                removed.insert(room.id);
            } else {
                survivors.insert(room.id);
            }
            inputs.push((game, room.id, should_remove));
        }
        if expired {
            let outcome = db
                .cleanup_expired_rooms(
                    jiff::SignedDuration::from_mins(5),
                    jiff::SignedDuration::from_hours(1),
                    &protected,
                )
                .await
                .unwrap();
            assert_eq!(outcome.empty_rooms_cleaned, 2);
            assert_eq!(outcome.inactive_rooms_cleaned, 3);
        } else {
            let deleted = db
                .cleanup_empty_rooms(jiff::SignedDuration::from_mins(5), &protected)
                .await
                .unwrap();
            assert_eq!(deleted.into_iter().collect::<HashSet<_>>(), removed);
        }
        assert_eq!(
            db.rooms
                .read()
                .await
                .keys()
                .copied()
                .collect::<HashSet<_>>(),
            survivors
        );
        assert_eq!(
            db.room_liveness_monotonic
                .read()
                .await
                .keys()
                .copied()
                .collect::<HashSet<_>>(),
            survivors
        );
        assert_eq!(
            db.room_codes
                .read()
                .await
                .values()
                .copied()
                .collect::<HashSet<_>>(),
            survivors
        );
        assert_eq!(db.room_publication.read().await.len(), 1);
        for (game, id, should_remove) in inputs {
            if should_remove {
                let replacement = create_test_room(&db, &game, "SHARED").await.unwrap();
                assert_ne!(replacement.id, id);
                assert_eq!(
                    db.get_room(&game, "SHARED").await.unwrap().unwrap().id,
                    replacement.id
                );
            } else {
                assert!(db.get_room_by_id(&id).await.unwrap().is_some());
            }
        }
    }
}

impl InMemoryDatabase {
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn pause_authority_request_after_commit_for_test(&self) {
        self.pause_authority_request_after_commit
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) async fn wait_for_authority_request_commit_for_test(&self) {
        self.authority_request_commit_reached.notified().await;
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn release_authority_request_commit_for_test(&self) {
        self.pause_authority_request_after_commit
            .store(false, std::sync::atomic::Ordering::Release);
        self.release_authority_request_commit.notify_one();
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(super) async fn pause_after_authority_request_commit_for_test(&self) {
        if self
            .pause_authority_request_after_commit
            .load(std::sync::atomic::Ordering::Acquire)
        {
            self.authority_request_commit_reached.notify_one();
            self.release_authority_request_commit.notified().await;
        }
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn get_room_players_calls_for_test(&self) -> u32 {
        self.get_room_players_calls
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) async fn backdate_room_activity_for_test(
        &self,
        room_id: &RoomId,
        age: jiff::SignedDuration,
    ) {
        let mut rooms = self.rooms.write().await;
        let room = rooms.get_mut(room_id).expect("room exists");
        room.last_activity = jiff::Timestamp::now() - age;
        // Emulate GENUINE inactivity: both the wall-clock observability record
        // and the monotonic GC stamp move together, exactly as they would if no
        // activity had occurred for `age`. The emulated idle duration is stored
        // directly rather than subtracted from the clock, which would panic on
        // hosts whose monotonic epoch is younger than `age` (fresh CI virtual
        // machines).
        self.room_liveness_monotonic.write().await.insert(
            *room_id,
            RoomLiveness::AgedFor(
                std::time::Duration::try_from(age).expect("test ages are positive"),
            ),
        );
    }

    /// Move only the monotonic GC liveness stamp forward to "now", leaving the
    /// wall-clock `last_activity` untouched.
    ///
    /// Test-only emulation of a wall-clock step: production activity keeps both
    /// stamps in lockstep, so this one-sided refresh reproduces the exact state
    /// in which an NTP correction or host resume has made every wall timestamp
    /// look stale while members are monotonic-fresh.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) async fn refresh_room_monotonic_liveness_for_test(&self, room_id: &RoomId) {
        self.room_liveness_monotonic
            .write()
            .await
            .insert(*room_id, RoomLiveness::Live(tokio::time::Instant::now()));
    }
}

impl InMemoryDatabase {
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn fail_get_room_players_for_test(&self, fail: bool) {
        self.fail_get_room_players
            .store(fail, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn fail_get_room_by_id_for_test(&self, fail: bool) {
        self.fail_get_room_by_id
            .store(fail, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn fail_get_application_room_count_for_test(&self, fail: bool) {
        self.fail_get_application_room_count
            .store(fail, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn fail_clear_room_application_id_for_test(&self, fail: bool) {
        self.fail_clear_room_application_id
            .store(fail, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn fail_set_room_application_id_for_test(&self, fail: bool) {
        self.fail_set_room_application_id
            .store(fail, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn pause_next_get_application_room_count_for_test(&self) {
        self.get_application_room_count_calls
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.pause_get_application_room_count
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) async fn wait_for_paused_get_application_room_count_for_test(&self) {
        self.get_application_room_count_reached.notified().await;
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn release_paused_get_application_room_count_for_test(&self) {
        self.release_get_application_room_count.notify_one();
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn get_application_room_count_calls_for_test(&self) -> u32 {
        self.get_application_room_count_calls
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn pause_next_get_total_room_count_for_test(&self) {
        self.pause_get_total_room_count
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) async fn wait_for_paused_get_total_room_count_for_test(&self) {
        self.get_total_room_count_reached.notified().await;
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn release_paused_get_total_room_count_for_test(&self) {
        self.release_get_total_room_count.notify_one();
    }

    /// Rotation-stall determinism gate: used only by repository-only test
    /// modules (`moderation_tests`), so it is gated out of packaged builds
    /// together with them.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn pause_next_update_room_code_for_test(&self) {
        self.pause_update_room_code
            .store(1, std::sync::atomic::Ordering::Release);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn pause_after_update_room_code_commit_for_test(&self) {
        self.pause_update_room_code
            .store(2, std::sync::atomic::Ordering::Release);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) async fn wait_for_paused_update_room_code_for_test(&self) {
        self.update_room_code_reached.notified().await;
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn release_paused_update_room_code_for_test(&self) {
        self.release_update_room_code.notify_one();
    }

    /// Count narrow host snapshots separately from full selection snapshots.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn session_host_snapshot_reads_for_test(&self) -> u32 {
        self.session_host_snapshot_reads
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Observe requests that copy Direct metadata, including unused projections.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn session_direct_projection_reads_for_test(&self) -> u32 {
        self.session_direct_projection_reads
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn reset_get_room_by_id_calls_for_test(&self) {
        self.get_room_by_id_calls
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn get_room_by_id_calls_for_test(&self) -> u32 {
        self.get_room_by_id_calls
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn pause_next_get_room_by_id_for_test(&self) {
        self.pause_get_room_by_id
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn pause_next_add_player_for_test(&self) {
        self.pause_add_player_to_room
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn pause_next_get_room_players_for_test(&self) {
        // The arming is process-global: the next `get_room_players` call
        // from ANY task consumes it. Deterministic use requires a test with
        // no concurrent `get_room_players` callers (joins, ready toggles,
        // and finalize paths read membership through the room coordinator).
        self.pause_get_room_players
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) async fn wait_for_paused_get_room_players_for_test(&self) {
        self.get_room_players_reached.notified().await;
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn release_paused_get_room_players_for_test(&self) {
        self.release_get_room_players.notify_one();
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) async fn wait_for_paused_add_player_for_test(&self) {
        self.add_player_reached.notified().await;
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn release_paused_add_player_for_test(&self) {
        self.release_add_player.notify_one();
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) async fn wait_for_paused_get_room_by_id_for_test(&self) {
        self.get_room_by_id_reached.notified().await;
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn release_paused_get_room_by_id_for_test(&self) {
        self.release_get_room_by_id.notify_one();
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn fail_remove_player_from_room_for_test(&self, fail: bool) {
        self.fail_remove_player_from_room
            .store(fail, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn pause_next_removed_player_for_test(&self) {
        self.pause_removed_player
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) async fn wait_for_removed_player_for_test(&self) {
        self.removed_player_reached.notified().await;
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn release_removed_player_for_test(&self) {
        self.release_removed_player.notify_one();
    }

    /// Arms the one-shot "delete the room at the next membership write"
    /// injection (see the `delete_room_during_add_once` field doc).
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn delete_room_during_next_add_for_test(&self) {
        self.delete_room_during_add_once
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn fail_update_player_name_for_test(&self, fail: bool) {
        self.fail_update_player_name
            .store(fail, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn miss_next_update_player_name_for_test(&self) {
        self.miss_update_player_name_once
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn fail_next_set_room_max_spectators_for_test(&self) {
        self.fail_set_room_max_spectators_once
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn panic_next_set_room_max_spectators_for_test(&self) {
        self.panic_set_room_max_spectators_once
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn panic_next_update_player_name_for_test(&self) {
        self.panic_update_player_name_once
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn panic_after_next_pending_insert_for_test(&self) {
        self.panic_after_pending_insert_once
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn fail_next_delete_room_for_test(&self) {
        self.fail_delete_room_once
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Arms the one-shot storage-failure injection for the next
    /// `add_player_to_room` call (see the `fail_add_player_to_room_once`
    /// field doc).
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn fail_next_add_player_to_room_for_test(&self) {
        self.fail_add_player_to_room_once
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Arms the one-shot storage-failure injection for the next
    /// `request_room_authority` call (see the `fail_request_room_authority_once`
    /// field doc).
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn fail_next_request_room_authority_for_test(&self) {
        self.fail_request_room_authority_once
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn pause_next_publish_room_for_test(&self) {
        self.pause_publish_room_once
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) async fn wait_for_paused_publish_room_for_test(&self) {
        self.publish_room_reached.notified().await;
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn release_paused_publish_room_for_test(&self) {
        self.release_publish_room.notify_one();
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn pause_next_update_player_connection_info_for_test(&self) {
        self.pause_update_player_connection_info_once
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) async fn wait_for_update_player_connection_info_for_test(&self) {
        self.update_player_connection_info_reached.notified().await;
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn release_update_player_connection_info_for_test(&self) {
        self.release_update_player_connection_info.notify_one();
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn fail_remove_spectator_from_room_for_test(&self, fail: bool) {
        self.fail_remove_spectator_from_room
            .store(fail, std::sync::atomic::Ordering::Relaxed);
    }
}
