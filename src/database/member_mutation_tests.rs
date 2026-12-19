use super::tests::{age_room, create_test_room};
use super::*;

/// #1317: repairing flags renews both clocks even when the selected ID stays the same.
#[tokio::test(start_paused = true)]
async fn authority_flag_repair_renews_both_room_clocks_once() {
    for selected_member in [false, true] {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "authority", "REPAIR").await.unwrap();
        let member = *room.players.keys().next().unwrap();
        let selected = selected_member.then_some(member);
        {
            let mut rooms = db.rooms.write().await;
            let stored = rooms.get_mut(&room.id).unwrap();
            stored.authority_player = selected;
            stored.players.get_mut(&member).unwrap().is_authority = !selected_member;
        }
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert!(db.update_room_authority(&room.id, selected).await.unwrap());
        let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(after.authority_player, selected);
        assert_eq!(after.players[&member].is_authority, selected_member);
        assert!(after.last_activity > before.last_activity);
        let cleanup = db
            .cleanup_expired_rooms(
                jiff::SignedDuration::from_secs(300),
                jiff::SignedDuration::from_hours(1),
                &HashSet::new(),
            )
            .await
            .unwrap();
        assert!(
            cleanup.is_empty(),
            "repaired flags must renew monotonic liveness"
        );
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert!(db.update_room_authority(&room.id, selected).await.unwrap());
        assert_eq!(
            db.get_room_by_id(&room.id)
                .await
                .unwrap()
                .unwrap()
                .last_activity,
            before.last_activity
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
            cleanup.inactive_rooms_cleaned, 1,
            "consistent repetition must expire"
        );
    }
}

/// #636: check exact membership and return stale decisions without the liveness lock.
#[tokio::test]
async fn finalization_membership_requires_a_permutation_without_duplicates() {
    for count in [1, 2, 4, 15, 16, 17, 64, 255] {
        let db = InMemoryDatabase::new();
        let room = db
            .create_room(
                "finalize".into(),
                Some(format!("FINAL{count}")),
                count,
                true,
                Uuid::new_v4(),
                "relay".into(),
                "default".into(),
                None,
            )
            .await
            .unwrap();
        let template = room.players.values().next().unwrap();
        for _ in 1..count {
            let mut player = template.clone();
            player.id = Uuid::new_v4();
            assert!(db.add_player_to_room(&room.id, player).await.unwrap());
        }
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        let expected = FinalizeRoomGameExpectation::from_room(&before);
        for invalid in ["absent", "short", "long", "duplicate", "authority", "state"] {
            let mut changed = expected.clone();
            match invalid {
                "absent" => changed.members[0] = Uuid::nil(),
                "short" => {
                    changed.members.pop();
                }
                "long" => changed.members.push(Uuid::nil()),
                "duplicate" => {
                    if changed.members.len() == 1 {
                        continue;
                    }
                    changed.members[1] = changed.members[0];
                    if count <= 16 {
                        changed.members.sort_unstable();
                    }
                }
                "authority" => changed.authority_player = None,
                "state" => changed.lobby_state = crate::protocol::LobbyState::Lobby,
                _ => unreachable!(),
            }
            let liveness = db.room_liveness_monotonic.write().await;
            let mut finalize = std::pin::pin!(db.finalize_room_game(&room.id, &changed));
            assert!(
                matches!(
                    futures_util::poll!(finalize.as_mut()),
                    std::task::Poll::Ready(Ok(FinalizeRoomGameOutcome::SnapshotChanged))
                ),
                "{count}: {invalid} must return without waiting for liveness"
            );
            assert!(matches!(liveness[&room.id], RoomLiveness::AgedFor(_)));
            drop(liveness);
            let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
            assert_eq!(after.last_activity, before.last_activity);
            assert_eq!(after.lobby_state, before.lobby_state);
            assert_eq!(after.ready_players, before.ready_players);
            assert!(after.players.values().all(|player| !player.is_ready));
        }
        let mut valid = expected.clone();
        valid.members.sort_unstable();
        if matches!(count, 4 | 17 | 255) {
            valid.members.rotate_left(1);
        }
        let original = valid.clone();
        assert_eq!(
            db.finalize_room_game(&room.id, &valid).await.unwrap(),
            FinalizeRoomGameOutcome::Finalized
        );
        assert_eq!(valid, original, "caller snapshot stays unchanged");
        let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(
            after.ready_players, expected.members,
            "stored member order stays unchanged"
        );
        assert!(after.players.values().all(|player| player.is_ready));
        let liveness = db.room_liveness_monotonic.write().await;
        let finalized_at = after.game_finalized_at;
        for (room_id, expected) in [(room.id, &valid), (Uuid::nil(), &valid)] {
            let mut finalize = std::pin::pin!(db.finalize_room_game(&room_id, expected));
            match futures_util::poll!(finalize.as_mut()) {
                std::task::Poll::Ready(Ok(FinalizeRoomGameOutcome::AlreadyFinalized)) => {
                    assert_eq!(room_id, room.id);
                }
                std::task::Poll::Ready(Err(error)) => {
                    assert_eq!(room_id, Uuid::nil());
                    assert_eq!(error.to_string(), "room not found while finalizing game");
                }
                outcome => panic!("unexpected finalization result for {room_id}: {outcome:?}"),
            }
        }
        assert!(matches!(liveness[&room.id], RoomLiveness::Live(_)));
        let after_repeat = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(after_repeat.game_finalized_at, finalized_at);
        assert_eq!(after_repeat.last_activity, after.last_activity);
    }
}

/// Apply one metadata write through the public storage trait.
async fn apply_metadata_change(
    db: &InMemoryDatabase,
    room: &Room,
    operation: &str,
    member: PlayerId,
) -> bool {
    match operation {
        "name" => db
            .update_player_name(&room.id, &member, "new name")
            .await
            .unwrap(),
        "connection" => db
            .update_player_connection_info(
                &room.id,
                &member,
                ConnectionInfo::Direct {
                    host: "localhost".into(),
                    port: 1234,
                },
            )
            .await
            .unwrap(),
        "clear" => db
            .clear_player_connection_info(&room.id, &member)
            .await
            .unwrap(),
        _ => unreachable!(),
    }
}

/// #1309: each changed field renews both clocks for a full expiry window.
#[tokio::test(start_paused = true)]
async fn player_metadata_changes_renew_room_expiry() {
    for operation in ["name", "connection", "clear"] {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "metadata", "METADATA").await.unwrap();
        let member = *room.players.keys().next().unwrap();
        if operation == "clear" {
            assert!(apply_metadata_change(&db, &room, "connection", member).await);
        }
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert!(apply_metadata_change(&db, &room, operation, member).await);
        let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert!(
            after.last_activity > before.last_activity,
            "{operation}: wall clock"
        );
        match operation {
            "name" => assert_eq!(after.players[&member].name, "new name"),
            "connection" => assert!(matches!(
                after.players[&member].connection_info.as_deref(),
                Some(ConnectionInfo::Direct { port: 1234, .. })
            )),
            "clear" => assert!(after.players[&member].connection_info.is_none()),
            _ => unreachable!(),
        }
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
            "{operation}: eventually expires"
        );
    }
}

/// #1309: repeated values and absent rows cannot extend room lifetime.
#[tokio::test(start_paused = true)]
async fn unchanged_and_absent_player_metadata_preserves_expiry() {
    for operation in ["name", "connection", "clear"] {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "metadata", "NOCHANGE").await.unwrap();
        let member = *room.players.keys().next().unwrap();
        assert!(apply_metadata_change(&db, &room, operation, member).await);
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert!(apply_metadata_change(&db, &room, operation, member).await);
        assert!(!apply_metadata_change(&db, &room, operation, Uuid::nil()).await);
        let mut absent = room.clone();
        absent.id = Uuid::nil();
        assert!(!apply_metadata_change(&db, &absent, operation, member).await);
        let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(after.last_activity, before.last_activity, "{operation}");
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
            "{operation}: no extension"
        );
    }
}

/// #636: unchanged values and missing rows do not need a liveness write.
#[tokio::test]
async fn unchanged_player_metadata_does_not_wait_for_room_liveness() {
    let mut unnecessary_waits = Vec::new();
    for operation in ["name", "connection", "clear"] {
        for missing in ["neither", "member", "room"] {
            let db = InMemoryDatabase::new();
            let room = create_test_room(&db, "metadata", "NOLOCK").await.unwrap();
            let member = *room.players.keys().next().unwrap();
            assert!(apply_metadata_change(&db, &room, operation, member).await);
            age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
            let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
            let mut target = room.clone();
            if missing == "room" {
                target.id = Uuid::nil();
            }
            let player = if missing == "member" {
                Uuid::nil()
            } else {
                member
            };
            let liveness = db.room_liveness_monotonic.write().await;
            let mut change = Box::pin(apply_metadata_change(&db, &target, operation, player));
            let result = futures_util::poll!(&mut change);
            if result != std::task::Poll::Ready(missing == "neither") {
                unnecessary_waits.push(format!("{operation}, missing {missing}: {result:?}"));
            }
            drop(change);
            assert!(db.rooms.try_write().is_ok(), "room guard must be released");
            let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
            assert_eq!(after.last_activity, before.last_activity);
            assert_eq!(
                serde_json::to_value(&after.players).unwrap(),
                serde_json::to_value(&before.players).unwrap()
            );
            assert!(matches!(liveness[&room.id], RoomLiveness::AgedFor(_)));
        }
    }
    assert!(
        unnecessary_waits.is_empty(),
        "unnecessary liveness waits: {unnecessary_waits:?}"
    );
}

/// #1309: a cancelled metadata write cannot commit before its expiry lock.
#[tokio::test]
async fn cancelled_player_metadata_preserves_room_and_clock() {
    for operation in ["name", "connection", "clear"] {
        let db = InMemoryDatabase::new();
        let room = create_test_room(&db, "metadata", "CANCELMETA")
            .await
            .unwrap();
        let member = *room.players.keys().next().unwrap();
        if operation == "clear" {
            assert!(apply_metadata_change(&db, &room, "connection", member).await);
        }
        age_room(&db, &room.id, jiff::SignedDuration::from_hours(2)).await;
        let before = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        let liveness = db.room_liveness_monotonic.write().await;
        {
            let change = apply_metadata_change(&db, &room, operation, member);
            let mut change = std::pin::pin!(change);
            assert!(
                futures_util::poll!(change.as_mut()).is_pending(),
                "{operation}"
            );
            assert!(db.rooms.try_read().is_err());
        }
        let after = db.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(after.last_activity, before.last_activity);
        assert_eq!(
            serde_json::to_value(&after.players[&member]).unwrap(),
            serde_json::to_value(&before.players[&member]).unwrap()
        );
        assert!(matches!(liveness[&room.id], RoomLiveness::AgedFor(_)));
    }
}

/// #636: existence reads include pending rows and follow deletion without snapshots.
#[tokio::test]
async fn room_existence_tracks_pending_published_and_deleted_rows() {
    let db = InMemoryDatabase::new();
    assert!(!db.room_exists(&Uuid::nil()).await.unwrap());
    let room = db
        .create_pending_room_classified(
            "existence-雪".into(),
            Some("EXISTS".into()),
            4,
            true,
            Uuid::new_v4(),
            "relay".into(),
            "default".into(),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(db.room_exists(&room.id).await.unwrap());
    assert!(!db.is_room_published(&room.id).await.unwrap());
    db.publish_room(&room.id).await.unwrap();
    assert!(db.room_exists(&room.id).await.unwrap());
    assert!(db.is_room_published(&room.id).await.unwrap());
    db.fail_get_room_by_id_for_test(true);
    assert!(db.room_exists(&room.id).await.is_err());
    db.fail_get_room_by_id_for_test(false);
    assert!(db.delete_room(&room.id).await.unwrap());
    assert!(!db.room_exists(&room.id).await.unwrap());
    assert!(!db.room_exists(&Uuid::nil()).await.unwrap());
}

/// ID-only lookup retains code scope, publication visibility and stale-index handling.
#[tokio::test]
async fn room_id_lookup_matches_full_snapshots_through_publication_rotation_and_deletion() {
    let db = InMemoryDatabase::new();
    let room = db
        .create_pending_room_classified(
            "lookup".into(),
            Some("BEFORE".into()),
            4,
            true,
            Uuid::new_v4(),
            "relay".into(),
            "test".into(),
            None,
            None,
        )
        .await
        .unwrap();
    for stage in ["pending", "published", "rotated", "deleted", "reused"] {
        match stage {
            "published" => db.publish_room(&room.id).await.unwrap(),
            "rotated" => {
                db.update_room_code(&room.id, "AFTER1".into())
                    .await
                    .unwrap();
            }
            "deleted" => {
                assert!(db.delete_room(&room.id).await.unwrap());
            }
            "reused" => {
                create_test_room(&db, "lookup", "BEFORE").await.unwrap();
            }
            _ => {}
        }
        for (game, code) in [
            ("lookup", "BEFORE"),
            ("lookup", "AFTER1"),
            ("other", "BEFORE"),
            ("lookup", "before"),
        ] {
            assert_eq!(
                db.get_room_id(game, code).await.unwrap(),
                db.get_room(game, code).await.unwrap().map(|room| room.id),
                "stage={stage}, game={game}, code={code}"
            );
        }
    }
    let stale = Uuid::new_v4();
    db.room_codes
        .write()
        .await
        .insert("lookup".into(), "STALE1".into(), stale);
    assert_eq!(db.get_room_id("lookup", "STALE1").await.unwrap(), None);
}

/// The projection must wait for every lock that protects a full code lookup.
#[tokio::test]
async fn room_id_lookup_serializes_with_membership_codes_and_publication() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "lookup", "LOCKED").await.unwrap();
    {
        let guard = db.rooms.write().await;
        let lookup = db.get_room_id("lookup", "LOCKED");
        tokio::pin!(lookup);
        assert!(futures_util::poll!(&mut lookup).is_pending());
        drop(guard);
        assert_eq!(lookup.await.unwrap(), Some(room.id));
    }
    {
        let guard = db.room_codes.write().await;
        let lookup = db.get_room_id("lookup", "LOCKED");
        tokio::pin!(lookup);
        assert!(futures_util::poll!(&mut lookup).is_pending());
        drop(guard);
        assert_eq!(lookup.await.unwrap(), Some(room.id));
    }
    {
        let guard = db.room_publication.write().await;
        let lookup = db.get_room_id("lookup", "LOCKED");
        tokio::pin!(lookup);
        assert!(futures_util::poll!(&mut lookup).is_pending());
        drop(guard);
        assert_eq!(lookup.await.unwrap(), Some(room.id));
    }
}

/// #826: session members, authority and state share one atomic room read.
#[tokio::test]
async fn session_snapshot_preserves_pending_members_policy_and_read_failures() {
    let database = InMemoryDatabase::new();
    let room = database
        .create_pending_room_classified(
            "session-snapshot".into(),
            Some("SNAP01".into()),
            4,
            true,
            PlayerId::from_u128(1),
            "relay".into(),
            "region".into(),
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
        {
            let mut rooms = database.rooms.write().await;
            let stored = rooms.get_mut(&room.id).unwrap();
            stored.lobby_state = state.clone();
            let player = stored.players.values_mut().next().unwrap();
            player.name = "名称\0with metadata".into();
            player.connection_info = Some(Box::new(ConnectionInfo::Custom {
                data: serde_json::json!({"nested": ["exact", 17]}),
            }));
            player.epoch = Some(7);
            player.seq = Some(19);
        }
        let expected = database.get_room_by_id(&room.id).await.unwrap().unwrap();
        let snapshot = database
            .get_room_session_snapshot(&room.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.lobby_state, state);
        assert_eq!(snapshot.authority_player, expected.authority_player);
        assert_eq!(snapshot.players.len(), expected.players.len());
        for player in snapshot.players {
            assert_eq!(
                serde_json::to_value(&player).unwrap(),
                serde_json::to_value(&expected.players[&player.id]).unwrap()
            );
            assert_eq!(player.region_id, expected.players[&player.id].region_id);
        }
    }
    let held = database.rooms.write().await;
    let mut read = Box::pin(database.get_room_session_snapshot(&room.id));
    assert!(futures_util::poll!(&mut read).is_pending());
    drop(read);
    drop(held);
    database.publish_room(&room.id).await.unwrap();
    database
        .update_room_authority(&room.id, None)
        .await
        .unwrap();
    assert_eq!(
        database
            .get_room_session_snapshot(&room.id)
            .await
            .unwrap()
            .unwrap()
            .authority_player,
        None
    );
    database
        .fail_get_room_by_id
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(database.get_room_session_snapshot(&room.id).await.is_err());
    database
        .fail_get_room_by_id
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(database.delete_room(&room.id).await.unwrap());
    assert!(database
        .get_room_session_snapshot(&room.id)
        .await
        .unwrap()
        .is_none());
}

/// #826: code and roster stay paired across pending visibility, cancellation and errors.
#[tokio::test]
async fn spectator_snapshot_preserves_atomic_code_roster_and_read_failures() {
    let database = InMemoryDatabase::new();
    let room = database
        .create_pending_room_classified(
            "spectator-snapshot".into(),
            Some("SPEC01".into()),
            4,
            true,
            PlayerId::from_u128(1),
            "relay".into(),
            "region".into(),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(!database.is_room_published(&room.id).await.unwrap());
    for count in [0_u128, 1, 255] {
        {
            let mut rooms = database.rooms.write().await;
            let stored = rooms.get_mut(&room.id).unwrap();
            stored.code = format!("SPEC{count:03}");
            stored.spectators.clear();
            for index in 0..count {
                let id = PlayerId::from_u128(index + 2);
                stored.spectators.insert(
                    id,
                    SpectatorInfo {
                        id,
                        name: format!("名称\0-{index}"),
                        connected_at: Some(jiff::Timestamp::from_second(1234).unwrap()),
                        sender_index: None,
                        game_data_codecs: None,
                        game_data_format: None,
                    },
                );
            }
        }
        let expected = database.get_room_by_id(&room.id).await.unwrap().unwrap();
        let actual = database
            .get_room_spectator_snapshot(&room.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(actual.room_code, expected.code);
        assert_eq!(actual.spectators.len(), expected.spectators.len());
        for spectator in actual.spectators {
            assert_eq!(
                serde_json::to_value(&spectator).unwrap(),
                serde_json::to_value(&expected.spectators[&spectator.id]).unwrap()
            );
        }
    }
    let mut held = database.rooms.write().await;
    let mut read = Box::pin(database.get_room_spectator_snapshot(&room.id));
    assert!(futures_util::poll!(&mut read).is_pending());
    drop(read);
    let stored = held.get_mut(&room.id).unwrap();
    stored.code = "PAIRED".into();
    stored.spectators.clear();
    drop(held);
    let actual = database
        .get_room_spectator_snapshot(&room.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual.room_code, "PAIRED");
    assert!(actual.spectators.is_empty());
    database
        .fail_get_room_by_id
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(database
        .get_room_spectator_snapshot(&room.id)
        .await
        .is_err());
    database
        .fail_get_room_by_id
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(database.delete_room(&room.id).await.unwrap());
    assert!(database
        .get_room_spectator_snapshot(&room.id)
        .await
        .unwrap()
        .is_none());
}

/// #826: session members, authority and state share one atomic room read.
#[tokio::test]
async fn session_selection_preserves_pending_members_policy_and_read_failures() {
    let database = InMemoryDatabase::new();
    let room = database
        .create_pending_room_classified(
            "session-snapshot".into(),
            Some("SNAP01".into()),
            4,
            true,
            PlayerId::from_u128(1),
            "relay".into(),
            "region".into(),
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
        {
            let mut rooms = database.rooms.write().await;
            let stored = rooms.get_mut(&room.id).unwrap();
            stored.lobby_state = state.clone();
            let player = stored.players.values_mut().next().unwrap();
            player.name = "名称\0with metadata".into();
            player.connection_info = Some(Box::new(ConnectionInfo::Custom {
                data: serde_json::json!({"nested": ["exact", 17]}),
            }));
            player.epoch = Some(7);
            player.seq = Some(19);
        }
        let expected = database.get_room_by_id(&room.id).await.unwrap().unwrap();
        let snapshot = database
            .get_room_session_selection_snapshot(&room.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.lobby_state, state);
        assert_eq!(snapshot.authority_player, expected.authority_player);
        assert_eq!(snapshot.players.len(), expected.players.len());
        for player in snapshot.players {
            assert_eq!(player, SessionPlayer::from(&expected.players[&player.id]));
        }
    }
    let held = database.rooms.write().await;
    let mut read = Box::pin(database.get_room_session_selection_snapshot(&room.id));
    assert!(futures_util::poll!(&mut read).is_pending());
    drop(read);
    drop(held);
    database.publish_room(&room.id).await.unwrap();
    database
        .update_room_authority(&room.id, None)
        .await
        .unwrap();
    assert_eq!(
        database
            .get_room_session_selection_snapshot(&room.id)
            .await
            .unwrap()
            .unwrap()
            .authority_player,
        None
    );
    database
        .fail_get_room_by_id
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(database
        .get_room_session_selection_snapshot(&room.id)
        .await
        .is_err());
    database
        .fail_get_room_by_id
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(database.delete_room(&room.id).await.unwrap());
    assert!(database
        .get_room_session_selection_snapshot(&room.id)
        .await
        .unwrap()
        .is_none());
}

/// #1380/#1381: selection retains only valid Direct endpoints and exact identity fields.
#[tokio::test]
async fn session_player_projection_preserves_fields_and_validated_endpoints() {
    let database = InMemoryDatabase::new();
    let mut room = create_test_room(&database, "selection", "SELECT")
        .await
        .unwrap();
    let player = room.players.values_mut().next().unwrap();
    player.name = "名称".into();
    for (info, endpoint) in [
        (None, None),
        (
            Some(ConnectionInfo::Custom {
                data: serde_json::json!({"nested": ["large metadata"]}),
            }),
            None,
        ),
        (
            Some(ConnectionInfo::Direct {
                host: "192.0.2.1".into(),
                port: 7777,
            }),
            Some(crate::protocol::DirectEndpoint {
                host: "192.0.2.1".into(),
                port: 7777,
            }),
        ),
        (
            Some(ConnectionInfo::Direct {
                host: "".into(),
                port: 7777,
            }),
            None,
        ),
        (
            Some(ConnectionInfo::Direct {
                host: "192.0.2.1".into(),
                port: 0,
            }),
            None,
        ),
    ] {
        player.connection_info = info.map(Box::new);
        let before = serde_json::to_value(&player).unwrap();
        let selected = SessionPlayer::from(&*player);
        assert_eq!(selected.id, player.id);
        assert_eq!(selected.name, player.name);
        assert_eq!(selected.is_authority, player.is_authority);
        assert_eq!(selected.connected_at, player.connected_at);
        assert_eq!(selected.direct_endpoint, endpoint);
        assert_eq!(serde_json::to_value(&player).unwrap(), before);
    }
}

#[tokio::test]
async fn borrowed_code_index_preserves_games_rotation_and_last_room_cleanup() {
    let db = InMemoryDatabase::new();
    let first = create_test_room(&db, "game-未知", "SHARED").await.unwrap();
    let sibling = create_test_room(&db, "game-未知", "OTHER1").await.unwrap();
    let other_game = create_test_room(&db, "other", "SHARED").await.unwrap();
    assert_eq!(
        db.get_room_id("game-未知", "SHARED").await.unwrap(),
        Some(first.id)
    );
    assert_eq!(
        db.get_room_id("other", "SHARED").await.unwrap(),
        Some(other_game.id)
    );
    assert_eq!(db.get_room_id("absent", "SHARED").await.unwrap(), None);
    assert_eq!(db.get_room_id("game-未知", "missing").await.unwrap(), None);
    assert!(matches!(
        db.update_room_code(&first.id, "OTHER1".into()).await,
        Err(UpdateRoomCodeError::RoomCodeCollision { .. })
    ));
    assert_eq!(
        db.get_room_id("game-未知", "SHARED").await.unwrap(),
        Some(first.id)
    );
    let rotated = db
        .update_room_code(&first.id, "NEW001".into())
        .await
        .unwrap();
    assert_eq!(rotated.id, first.id);
    assert_eq!(db.get_room_id("game-未知", "SHARED").await.unwrap(), None);
    assert_eq!(
        db.get_room_id("game-未知", "NEW001").await.unwrap(),
        Some(first.id)
    );
    assert!(db.delete_room(&first.id).await.unwrap());
    assert_eq!(db.get_room_id("game-未知", "NEW001").await.unwrap(), None);
    assert_eq!(
        db.get_room_id("game-未知", "OTHER1").await.unwrap(),
        Some(sibling.id)
    );
    assert!(db.delete_room(&sibling.id).await.unwrap());
    assert!(!db.room_codes.read().await.games.contains_key("game-未知"));
    assert_eq!(
        db.get_room_id("other", "SHARED").await.unwrap(),
        Some(other_game.id)
    );
    assert!(db.delete_room(&other_game.id).await.unwrap());
    assert!(db.room_codes.read().await.is_empty());
    let replacement = create_test_room(&db, "game-未知", "SHARED").await.unwrap();
    assert_ne!(replacement.id, first.id);
    assert_eq!(
        db.get_room_id("game-未知", "SHARED").await.unwrap(),
        Some(replacement.id)
    );
}

/// #1418: lifecycle reads retain pending visibility, empty state and storage errors.
#[tokio::test]
async fn session_lifecycle_snapshot_is_atomic_and_preserves_storage_semantics() {
    let database = InMemoryDatabase::new();
    let room = database
        .create_pending_room_classified(
            "lifecycle".into(),
            Some("LIFECY".into()),
            4,
            true,
            PlayerId::from_u128(1),
            "relay".into(),
            "region".into(),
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
            .lobby_state = state.clone();
        assert_eq!(
            database
                .get_room_session_lifecycle_snapshot(&room.id)
                .await
                .unwrap(),
            Some(RoomSessionLifecycleSnapshot {
                lobby_state: state,
                has_players: true
            })
        );
    }
    assert!(!database.is_room_published(&room.id).await.unwrap());
    let held = database.rooms.write().await;
    let mut read = Box::pin(database.get_room_session_lifecycle_snapshot(&room.id));
    assert!(futures_util::poll!(&mut read).is_pending());
    drop(read);
    drop(held);
    database.publish_room(&room.id).await.unwrap();
    database
        .rooms
        .write()
        .await
        .get_mut(&room.id)
        .unwrap()
        .players
        .clear();
    assert_eq!(
        database
            .get_room_session_lifecycle_snapshot(&room.id)
            .await
            .unwrap(),
        Some(RoomSessionLifecycleSnapshot {
            lobby_state: crate::protocol::LobbyState::Finalized,
            has_players: false
        })
    );
    database
        .fail_get_room_by_id
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(database
        .get_room_session_lifecycle_snapshot(&room.id)
        .await
        .is_err());
    database
        .fail_get_room_by_id
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(database.delete_room(&room.id).await.unwrap());
    assert_eq!(
        database
            .get_room_session_lifecycle_snapshot(&room.id)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn direct_endpoint_read_matches_validated_member_without_roster_projection() {
    let db = InMemoryDatabase::new();
    let room = create_test_room(&db, "endpoint-read", "EPREAD")
        .await
        .unwrap();
    let member = *room.players.keys().next().unwrap();
    assert_eq!(
        db.get_player_direct_endpoint(&room.id, &member)
            .await
            .unwrap(),
        None
    );
    for info in [
        ConnectionInfo::Direct {
            host: "192.0.2.17".into(),
            port: 7777,
        },
        ConnectionInfo::Direct {
            host: "0.0.0.0".into(),
            port: 7777,
        },
        ConnectionInfo::Custom {
            data: serde_json::json!({"endpoint": "not direct"}),
        },
    ] {
        db.update_player_connection_info(&room.id, &member, info.clone())
            .await
            .unwrap();
        assert_eq!(
            db.get_player_direct_endpoint(&room.id, &member)
                .await
                .unwrap(),
            crate::protocol::DirectEndpoint::from_connection_info(&info)
        );
        for (host, port) in [
            ("192.0.2.17", 7777),
            ("192.0.2.18", 7777),
            ("192.0.2.17", 7778),
            ("0.0.0.0", 7777),
        ] {
            let expected = crate::protocol::DirectEndpoint::from_connection_info(&info)
                .is_some_and(|endpoint| endpoint.host == host && endpoint.port == port);
            assert_eq!(
                db.player_direct_endpoint_matches(&room.id, &member, host, port)
                    .await
                    .unwrap(),
                expected
            );
        }
    }
    assert_eq!(
        db.get_player_direct_endpoint(&room.id, &Uuid::new_v4())
            .await
            .unwrap(),
        None
    );
    assert!(!db
        .player_direct_endpoint_matches(&room.id, &Uuid::nil(), "192.0.2.17", 7777)
        .await
        .unwrap());
    let held = db.rooms.write().await;
    let mut read = Box::pin(db.get_player_direct_endpoint(&room.id, &member));
    assert!(futures_util::poll!(&mut read).is_pending());
    drop(read);
    let mut comparison =
        Box::pin(db.player_direct_endpoint_matches(&room.id, &member, "192.0.2.17", 7777));
    assert!(futures_util::poll!(&mut comparison).is_pending());
    drop(comparison);
    drop(held);
    db.fail_get_room_by_id
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(db
        .get_player_direct_endpoint(&room.id, &member)
        .await
        .is_err());
    assert!(db
        .player_direct_endpoint_matches(&room.id, &member, "192.0.2.17", 7777)
        .await
        .is_err());
    db.fail_get_room_by_id
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(db.delete_room(&room.id).await.unwrap());
    assert!(!db
        .player_direct_endpoint_matches(&room.id, &member, "192.0.2.17", 7777)
        .await
        .unwrap());
    assert_eq!(
        db.get_player_direct_endpoint(&room.id, &member)
            .await
            .unwrap(),
        None
    );
}

/// Pin host-snapshot visibility, missing members, lock waits and read failures.
#[tokio::test]
async fn session_host_snapshot_preserves_pending_membership_and_read_failures() {
    let database = InMemoryDatabase::new();
    let host_id = PlayerId::from_u128(1);
    let room = database
        .create_pending_room_classified(
            "host-snapshot".into(),
            Some("HOSTSN".into()),
            4,
            true,
            host_id,
            "relay".into(),
            "region".into(),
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
            .lobby_state = state.clone();
        let expected = database
            .get_room_session_selection_snapshot(&room.id)
            .await
            .unwrap()
            .unwrap();
        let actual = database
            .get_room_session_host_snapshot(&room.id, &host_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(actual.lobby_state, state);
        assert_eq!(
            actual.host,
            expected
                .players
                .into_iter()
                .find(|player| player.id == host_id)
        );
    }
    assert!(!database.is_room_published(&room.id).await.unwrap());
    assert_eq!(
        database
            .get_room_session_host_snapshot(&room.id, &PlayerId::from_u128(99))
            .await
            .unwrap()
            .unwrap()
            .host,
        None
    );
    let held = database.rooms.write().await;
    let mut read = Box::pin(database.get_room_session_host_snapshot(&room.id, &host_id));
    assert!(futures_util::poll!(&mut read).is_pending());
    drop(read);
    drop(held);
    database
        .fail_get_room_by_id
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(database
        .get_room_session_host_snapshot(&room.id, &host_id)
        .await
        .is_err());
    database
        .fail_get_room_by_id
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(database.delete_room(&room.id).await.unwrap());
    assert_eq!(
        database
            .get_room_session_host_snapshot(&room.id, &host_id)
            .await
            .unwrap(),
        None
    );
}

/// #1568: canceling cleanup preparation releases every acquired storage fence.
#[tokio::test]
async fn canceled_cleanup_preparation_releases_partial_storage_fences() {
    let database = InMemoryDatabase::new();
    let room = create_test_room(&database, "gc-cancel", "GCCAN1")
        .await
        .unwrap();
    let codes = database.room_codes.write().await;
    let mut preparation = Box::pin(database.lease_room_cleanup());
    assert!(futures_util::poll!(&mut preparation).is_pending());
    let mut lookup = Box::pin(database.get_room_by_id(&room.id));
    assert!(futures_util::poll!(&mut lookup).is_pending());
    drop(preparation);
    assert!(matches!(
        futures_util::poll!(&mut lookup),
        std::task::Poll::Ready(Ok(Some(_)))
    ));
    drop(lookup);
    drop(codes);
    let lease = database.lease_room_cleanup().await.unwrap().unwrap();
    assert!(lease
        .cleanup_empty(jiff::SignedDuration::ZERO, &HashSet::new())
        .is_empty());
    assert!(database.room_exists(&room.id).await.unwrap());
}

/// #636: membership-only reads preserve pending visibility, missing rows and read failures.
#[tokio::test]
async fn member_snapshot_preserves_room_visibility_and_storage_errors() {
    let database = InMemoryDatabase::new();
    let actor = PlayerId::from_u128(1);
    let missing = PlayerId::from_u128(2);
    let room = database
        .create_pending_room_classified(
            "member-view".into(),
            Some("MBVIEW".into()),
            4,
            true,
            actor,
            "relay".into(),
            "test".into(),
            None,
            None,
        )
        .await
        .unwrap();
    for published in [false, true] {
        if published {
            database.publish_room(&room.id).await.unwrap();
        }
        for (player, is_member) in [(actor, true), (missing, false)] {
            assert_eq!(
                database
                    .get_room_member_snapshot(&room.id, &player)
                    .await
                    .unwrap(),
                Some(RoomMemberSnapshot {
                    is_member,
                    authority_player: Some(actor)
                })
            );
        }
    }
    assert_eq!(
        database
            .get_room_member_snapshot(&RoomId::nil(), &actor)
            .await
            .unwrap(),
        None
    );
    database.fail_get_room_by_id_for_test(true);
    assert!(database
        .get_room_member_snapshot(&room.id, &actor)
        .await
        .is_err());
    database.fail_get_room_by_id_for_test(false);
    database.pause_next_get_room_by_id_for_test();
    let mut read = Box::pin(database.get_room_member_snapshot(&room.id, &actor));
    assert!(futures_util::poll!(&mut read).is_pending());
    assert!(database
        .update_room_authority(&room.id, None)
        .await
        .unwrap());
    database.release_paused_get_room_by_id_for_test();
    assert_eq!(
        read.await.unwrap().unwrap(),
        RoomMemberSnapshot {
            is_member: true,
            authority_player: None
        }
    );
}

/// Host readiness preserves lifecycle, membership, endpoint validation and storage errors.
#[tokio::test]
async fn host_readiness_snapshot_preserves_atomic_storage_contract() {
    let database = InMemoryDatabase::new();
    let host_id = PlayerId::from_u128(1);
    let room = database
        .create_pending_room_classified(
            "host-readiness".into(),
            Some("HRDY01".into()),
            4,
            true,
            host_id,
            "relay".into(),
            "region".into(),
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
            .lobby_state = state.clone();
        for info in [
            None,
            Some(crate::protocol::ConnectionInfo::Direct {
                host: "192.0.2.1".into(),
                port: 7777,
            }),
            Some(crate::protocol::ConnectionInfo::Direct {
                host: "".into(),
                port: 7777,
            }),
            Some(crate::protocol::ConnectionInfo::Direct {
                host: "192.0.2.1".into(),
                port: 0,
            }),
            Some(crate::protocol::ConnectionInfo::Custom {
                data: serde_json::json!({"test":true}),
            }),
        ] {
            database
                .rooms
                .write()
                .await
                .get_mut(&room.id)
                .unwrap()
                .players
                .get_mut(&host_id)
                .unwrap()
                .connection_info = info.map(Box::new);
            for include_direct in [false, true] {
                for player in [host_id, PlayerId::nil()] {
                    let expected = database
                        .get_room_session_host_snapshot_for_transport(
                            &room.id,
                            &player,
                            include_direct,
                        )
                        .await
                        .unwrap()
                        .unwrap();
                    let actual = database
                        .get_room_session_host_readiness_snapshot(&room.id, &player, include_direct)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(actual.lobby_state, state);
                    assert_eq!(actual.host_present, expected.host.is_some());
                    assert_eq!(
                        actual.direct_endpoint_ready,
                        expected
                            .host
                            .is_some_and(|host| host.direct_endpoint.is_some())
                    );
                }
            }
        }
    }
    assert!(!database.is_room_published(&room.id).await.unwrap());
    let held = database.rooms.write().await;
    let mut read =
        Box::pin(database.get_room_session_host_readiness_snapshot(&room.id, &host_id, true));
    assert!(futures_util::poll!(&mut read).is_pending());
    drop(read);
    drop(held);
    database
        .fail_get_room_by_id
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(database
        .get_room_session_host_readiness_snapshot(&room.id, &host_id, true)
        .await
        .is_err());
    database
        .fail_get_room_by_id
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(database.delete_room(&room.id).await.unwrap());
    assert!(database
        .get_room_session_host_readiness_snapshot(&room.id, &host_id, true)
        .await
        .unwrap()
        .is_none());
}
