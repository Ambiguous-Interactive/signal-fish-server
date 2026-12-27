use super::*;

fn empty_room() -> Room {
    Room::new(
        "game".to_string(),
        "CODE01".to_string(),
        4,
        true,
        "relay".to_string(),
    )
}

/// #1306: state changes renew expiry; rejected and repeated calls do not.
#[test]
fn room_state_activity_tracks_changes_only() {
    let mut room = empty_room();
    let member = Uuid::from_u128(1);
    assert!(room.add_player(PlayerInfo {
        id: member,
        name: "member".into(),
        is_authority: false,
        is_ready: false,
        connected_at: None,
        connection_info: None,
        epoch: None,
        seq: None,
        sender_index: None,
        region_id: DEFAULT_REGION_ID.into(),
        game_data_codecs: None,
        game_data_format: None,
    }));
    let stale = room.created_at - jiff::SignedDuration::from_hours(2);
    for operation in ["lobby", "ready", "authority", "release", "finalize"] {
        room.last_activity = stale;
        match operation {
            "lobby" => assert!(room.enter_lobby()),
            "ready" => assert!(room.set_player_ready(&member, true)),
            "authority" => assert!(room.set_authority(Some(member))),
            "release" => assert!(room.clear_authority()),
            "finalize" => assert!(room.finalize_game()),
            _ => unreachable!(),
        }
        assert!(room.last_activity > stale, "{operation}");
        room.last_activity = stale;
        match operation {
            "lobby" => assert!(!room.enter_lobby()),
            "ready" => assert!(room.set_player_ready(&member, true)),
            "authority" => assert!(room.set_authority(Some(member))),
            "release" => assert!(room.clear_authority()),
            "finalize" => assert!(!room.finalize_game()),
            _ => unreachable!(),
        }
        assert_eq!(room.last_activity, stale, "{operation}: repeated call");
        assert!(!room.set_player_ready(&Uuid::nil(), true));
        assert!(!room.set_authority(Some(Uuid::nil())));
        assert_eq!(room.last_activity, stale, "{operation}: rejected call");
    }
    room.last_activity = stale;
    assert!(!room.set_player_ready(&member, false));
    room.supports_authority = false;
    assert!(!room.set_authority(Some(member)));
    assert_eq!(room.last_activity, stale);
}

/// #1320: repeated readiness must repair restored duplicates before start.
#[test]
fn repeated_readiness_repairs_duplicates_without_reordering_peers() {
    let mut room = empty_room();
    for number in 1..=2 {
        let id = Uuid::from_u128(number);
        room.players.insert(
            id,
            PlayerInfo {
                id,
                name: format!("member-{number}"),
                is_authority: false,
                is_ready: true,
                connected_at: None,
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: DEFAULT_REGION_ID.into(),
                game_data_codecs: None,
                game_data_format: None,
            },
        );
    }
    let member = Uuid::from_u128(1);
    let peer = Uuid::from_u128(2);
    room.ready_players = vec![peer, member, peer, member];
    assert!(!room.all_players_ready());
    assert!(room.set_player_ready(&member, true));
    assert_eq!(room.ready_players, [peer, member, peer]);
    assert!(!room.all_players_ready());
    assert!(room.set_player_ready(&peer, true));
    assert_eq!(room.ready_players, [peer, member]);
    assert!(room.all_players_ready());
    assert!(room.finalize_game());
    assert_eq!(room.lobby_state, LobbyState::Finalized);
}

/// #1320: list-only changes renew activity; consistent calls do not.
#[test]
fn ready_assignment_repairs_duplicate_entries_and_tracks_list_changes() {
    for ready in [false, true] {
        for copies in [0, 1, 2, 3] {
            for flag in [false, true] {
                let mut room = empty_room();
                let member = Uuid::from_u128(1);
                room.players.insert(
                    member,
                    PlayerInfo {
                        id: member,
                        name: "member".into(),
                        is_authority: false,
                        is_ready: flag,
                        connected_at: None,
                        connection_info: None,
                        epoch: None,
                        seq: None,
                        sender_index: None,
                        region_id: DEFAULT_REGION_ID.into(),
                        game_data_codecs: None,
                        game_data_format: None,
                    },
                );
                room.ready_players = vec![member; copies];
                let stale = room.created_at - jiff::SignedDuration::from_hours(2);
                room.last_activity = stale;
                assert!(room.set_player_ready(&member, ready));
                assert_eq!(
                    room.ready_players,
                    if ready { vec![member] } else { vec![] },
                    "ready={ready}, copies={copies}, flag={flag}"
                );
                assert_eq!(room.players[&member].is_ready, ready);
                assert_eq!(room.all_players_ready(), ready);
                let changed = flag != ready || copies != usize::from(ready);
                assert_eq!(
                    room.last_activity > stale,
                    changed,
                    "ready={ready}, copies={copies}, flag={flag}"
                );
                room.last_activity = stale;
                assert!(room.set_player_ready(&member, ready));
                assert_eq!(room.last_activity, stale);
                assert!(!room.set_player_ready(&Uuid::nil(), ready));
                assert_eq!(room.last_activity, stale);
                room.lobby_state = LobbyState::Finalized;
                let before = room.ready_players.clone();
                assert!(!room.set_player_ready(&member, !ready));
                assert_eq!(room.ready_players, before);
                assert_eq!(room.last_activity, stale);
            }
        }
    }
}

/// #1317: restored public room snapshots can carry stale authority flags.
#[test]
fn authority_assignment_reconciles_all_member_flags() {
    for previous in [None, Some(Uuid::from_u128(1)), Some(Uuid::nil())] {
        for selected in [None, Some(Uuid::from_u128(1)), Some(Uuid::from_u128(2))] {
            let mut room = empty_room();
            for number in 1..=3 {
                let id = Uuid::from_u128(number);
                room.players.insert(
                    id,
                    PlayerInfo {
                        id,
                        name: format!("member-{number}"),
                        is_authority: true,
                        is_ready: false,
                        connected_at: None,
                        connection_info: None,
                        epoch: None,
                        seq: None,
                        sender_index: None,
                        region_id: DEFAULT_REGION_ID.into(),
                        game_data_codecs: None,
                        game_data_format: None,
                    },
                );
            }
            room.authority_player = previous;
            let stale = room.created_at - jiff::SignedDuration::from_hours(2);
            room.last_activity = stale;
            let original = serde_json::to_value(&room.players).unwrap();
            assert!(!room.set_authority(Some(Uuid::nil())));
            assert_eq!(serde_json::to_value(&room.players).unwrap(), original);
            assert_eq!(room.authority_player, previous);
            assert_eq!(room.last_activity, stale);
            assert!(room.set_authority(selected));
            assert_eq!(room.authority_player, selected);
            for (id, player) in &room.players {
                assert_eq!(
                    player.is_authority,
                    Some(*id) == selected,
                    "previous={previous:?}, selected={selected:?}, member={id}"
                );
            }
            assert!(room.last_activity > stale);
            room.last_activity = stale;
            assert!(room.set_authority(selected));
            assert_eq!(room.last_activity, stale);
            let before = serde_json::to_value(&room.players).unwrap();
            assert!(!room.set_authority(Some(Uuid::nil())));
            assert_eq!(serde_json::to_value(&room.players).unwrap(), before);
            assert_eq!(room.authority_player, selected);
            assert_eq!(room.last_activity, stale);
            room.supports_authority = false;
            assert!(!room.clear_authority());
            assert_eq!(serde_json::to_value(&room.players).unwrap(), before);
            assert_eq!(room.authority_player, selected);
            assert_eq!(room.last_activity, stale);
        }
    }
}

/// Regression #1304: a room role stays exclusive until its holder leaves.
#[test]
fn room_admission_keeps_player_and_spectator_roles_exclusive() {
    for finalized in [false, true] {
        for spectator_first in [false, true] {
            let mut room = empty_room();
            room.max_spectators = Some(2);
            if finalized {
                room.lobby_state = LobbyState::Finalized;
            }
            let id = Uuid::from_u128(1);
            let player = PlayerInfo {
                id,
                name: "member".into(),
                is_authority: false,
                is_ready: finalized,
                connected_at: None,
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: DEFAULT_REGION_ID.into(),
                game_data_codecs: None,
                game_data_format: None,
            };
            if spectator_first {
                assert!(room.add_spectator(watcher(id)));
                let mut distinct_player = player.clone();
                distinct_player.id = Uuid::from_u128(2);
                assert!(room.add_player(distinct_player));
            } else {
                assert!(room.add_player(player.clone()));
                assert!(room.set_authority(Some(id)));
                assert!(room.add_spectator(watcher(Uuid::from_u128(2))));
            }
            let before = room.clone();
            if spectator_first {
                assert!(!room.add_player(player.clone()));
            } else {
                assert!(!room.add_spectator(watcher(id)));
            }
            assert_eq!(room.last_activity, before.last_activity);
            assert_eq!(room.authority_player, before.authority_player);
            assert_eq!(room.ready_players, before.ready_players);
            assert_eq!(
                serde_json::to_value(&room.players).unwrap(),
                serde_json::to_value(&before.players).unwrap()
            );
            assert_eq!(
                serde_json::to_value(&room.spectators).unwrap(),
                serde_json::to_value(&before.spectators).unwrap()
            );
            if spectator_first {
                assert!(room.remove_spectator(&id).is_some());
                assert!(room.add_player(player));
            } else {
                assert!(room.remove_player(&id).is_some());
                assert!(room.add_spectator(watcher(id)));
            }
        }
    }
}

// #1302: membership activity must restart the public expiry window.
#[test]
/// Successful membership changes restart expiry; refused changes do not.
fn player_membership_restarts_room_expiry_only_on_success() {
    let stale = jiff::Timestamp::new(946_684_800, 0).unwrap();
    let timeout = jiff::SignedDuration::from_secs(60);
    for finalized in [false, true] {
        let mut room = empty_room();
        room.max_players = 1;
        let created_at = room.created_at;
        if finalized {
            room.lobby_state = LobbyState::Finalized;
        }
        let id = Uuid::from_u128(1);
        let player = PlayerInfo {
            id,
            name: "member".into(),
            is_authority: false,
            is_ready: finalized,
            connected_at: None,
            connection_info: None,
            epoch: None,
            seq: None,
            sender_index: None,
            region_id: DEFAULT_REGION_ID.into(),
            game_data_codecs: None,
            game_data_format: None,
        };
        room.last_activity = stale;
        assert!(room.add_player(player.clone()));
        assert!(room.last_activity > stale, "join must refresh activity");
        assert_eq!(room.created_at, created_at);

        room.last_activity = stale;
        assert!(!room.add_player(player.clone()));
        assert_eq!(room.last_activity, stale, "duplicate is not activity");
        let mut extra = player;
        extra.id = Uuid::from_u128(2);
        assert!(!room.add_player(extra));
        assert_eq!(
            room.last_activity, stale,
            "full-room refusal is not activity"
        );
        assert!(room.remove_player(&Uuid::from_u128(3)).is_none());
        assert_eq!(room.last_activity, stale, "absent removal is not activity");

        assert!(room.remove_player(&id).is_some());
        assert!(
            room.last_activity > stale,
            "departure must restart empty expiry"
        );
        let emptied_at = room.last_activity;
        assert!(!room.is_expired_at(emptied_at + timeout, timeout, timeout));
        assert!(room.is_expired_at(
            emptied_at + timeout + jiff::SignedDuration::from_millis(1),
            timeout,
            timeout,
        ));
        assert!(room.remove_player(&id).is_none());
        assert_eq!(room.last_activity, emptied_at);
        assert_eq!(room.created_at, created_at);
    }
}

#[test]
/// Duplicate spectators must leave activity and the original record unchanged.
fn duplicate_room_spectator_admission_preserves_original() {
    for cap in [None, Some(1), Some(2)] {
        let mut room = empty_room();
        room.max_spectators = cap;
        let spectator = watcher(Uuid::from_u128(1));
        assert!(room.add_spectator(spectator.clone()));
        let activity = room.last_activity;
        let mut duplicate = spectator.clone();
        duplicate.name = "replacement".to_string();
        assert!(!room.add_spectator(duplicate), "cap={cap:?}");
        assert_eq!(room.spectators[&spectator.id].name, spectator.name);
        assert_eq!(room.last_activity, activity);
    }
}

#[test]
/// Duplicate players must not lose readiness or authority at any capacity.
fn duplicate_room_admission_preserves_ready_member() {
    let mut room = empty_room();
    let id = Uuid::from_u128(1);
    let player = PlayerInfo {
        id,
        name: "original".to_string(),
        is_authority: false,
        is_ready: false,
        connected_at: None,
        connection_info: None,
        epoch: None,
        seq: None,
        sender_index: None,
        region_id: DEFAULT_REGION_ID.to_string(),
        game_data_codecs: None,
        game_data_format: None,
    };
    assert!(room.add_player(player.clone()));
    assert!(room.set_player_ready(&id, true));
    assert!(room.set_authority(Some(id)));
    for capacity in [1, 4] {
        room.max_players = capacity;
        assert!(!room.add_player(player.clone()), "capacity={capacity}");
        assert!(room.players[&id].is_ready);
        assert!(room.players[&id].is_authority);
        assert_eq!(room.ready_players, [id]);
        assert_eq!(room.authority_player, Some(id));
    }
    assert!(room.remove_player(&id).is_some());
    assert!(room.add_player(player));
}

// #1300: a restored snapshot must not contradict current room state.
#[test]
fn room_admission_reconciles_stale_player_flags() {
    for finalized in [false, true] {
        for restored_ready in [false, true] {
            let mut room = empty_room();
            let id = Uuid::from_u128(1);
            let member = |id, ready| PlayerInfo {
                id,
                name: "member".to_string(),
                is_authority: true,
                is_ready: ready,
                connected_at: None,
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: DEFAULT_REGION_ID.to_string(),
                game_data_codecs: None,
                game_data_format: None,
            };
            assert!(room.add_player(member(id, false)));
            assert!(room.set_authority(Some(id)));
            assert!(room.set_player_ready(&id, true));
            if finalized {
                assert!(room.finalize_game());
            }
            let arriving = Uuid::from_u128(2);
            assert!(room.add_player(member(arriving, restored_ready)));
            let expected_ready = finalized && restored_ready;
            assert!(!room.players[&arriving].is_authority);
            assert_eq!(room.players[&arriving].is_ready, expected_ready);
            assert_eq!(room.ready_players.contains(&arriving), expected_ready);
            assert_eq!(room.authority_player, Some(id));
            let departed = room.remove_player(&id).unwrap();
            assert!(room.add_player(departed));
            assert!(!room.players[&id].is_authority);
            assert_eq!(room.players[&id].is_ready, finalized);
            assert_eq!(room.ready_players.contains(&id), finalized);
        }
    }
}

#[test]
fn lobby_promotion_preserves_waiting_readiness_and_start_preconditions() {
    for ready_count in 0..=2 {
        let mut room = empty_room();
        let members = [Uuid::from_u128(1), Uuid::from_u128(2)];
        for id in members {
            assert!(room.add_player(PlayerInfo {
                id,
                name: id.to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: None,
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: DEFAULT_REGION_ID.to_string(),
                game_data_codecs: None,
                game_data_format: None,
            }));
        }
        for id in members.iter().take(ready_count) {
            assert!(room.set_player_ready(id, true));
        }
        let ready_before = room.ready_players.clone();
        assert!(room.enter_lobby());
        assert_eq!(
            room.ready_players, ready_before,
            "ready_count={ready_count}"
        );
        assert_eq!(room.all_players_ready(), ready_count == members.len());
        for (position, id) in members.iter().enumerate() {
            assert_eq!(room.players[id].is_ready, position < ready_count);
        }
        let started_at = room.lobby_started_at;
        assert!(started_at.is_some());
        assert!(!room.enter_lobby());
        assert_eq!(room.lobby_started_at, started_at);
        assert_eq!(room.ready_players, ready_before);
        assert_eq!(room.finalize_game(), ready_count == members.len());
    }
}

/// Regression #1315: stale lists and flags must not start a game.
#[test]
fn finalization_requires_exact_ready_members_and_matching_flags() {
    let mut room = empty_room();
    let members = [Uuid::from_u128(1), Uuid::from_u128(2)];
    for id in members {
        assert!(room.add_player(PlayerInfo {
            id,
            name: id.to_string(),
            is_authority: false,
            is_ready: false,
            connected_at: None,
            connection_info: None,
            epoch: None,
            seq: None,
            sender_index: None,
            region_id: DEFAULT_REGION_ID.to_string(),
            game_data_codecs: None,
            game_data_format: None,
        }));
    }
    assert!(room.enter_lobby());
    assert!(room.set_player_ready(&members[0], true));
    for ready in [
        vec![members[0], members[0]],
        vec![members[0], Uuid::nil()],
        members.to_vec(),
    ] {
        let mut inconsistent = room.clone();
        inconsistent.ready_players = ready;
        let before = format!("{inconsistent:?}");
        assert!(!inconsistent.all_players_ready());
        assert!(!inconsistent.finalize_game());
        assert_eq!(format!("{inconsistent:?}"), before);
    }
    assert!(room.set_player_ready(&members[1], true));
    for ready in [vec![members[0], members[0]], vec![members[0], Uuid::nil()]] {
        let mut inconsistent = room.clone();
        inconsistent.ready_players = ready;
        let before = format!("{inconsistent:?}");
        assert!(!inconsistent.all_players_ready());
        assert!(!inconsistent.finalize_game());
        assert_eq!(format!("{inconsistent:?}"), before);
    }
    room.ready_players.reverse();
    assert!(room.all_players_ready());
    assert!(room.finalize_game());
    assert!(!room.all_players_ready());
    assert!(!room.finalize_game());
    assert!(!empty_room().all_players_ready());
}

/// `is_expired_at` times every window off `last_activity` at the caller's
/// `now`, so the whole matrix is deterministic:
/// - an empty room uses `empty_timeout` from the FINAL departure refresh,
///   NOT `created_at` (BUG-1 corollary B);
/// - an occupied room (players or spectators) uses `inactive_timeout`
///   (BUG-1 corollary A);
/// - the boundary is strict: exactly at the timeout the room survives.
#[test]
fn is_expired_at_times_windows_off_last_activity_at_the_callers_now() {
    let empty = jiff::SignedDuration::from_secs(300);
    let inactive = jiff::SignedDuration::from_secs(3600);
    let now = jiff::Timestamp::now();

    let created_long_ago = now - jiff::SignedDuration::from_hours(2);
    let player_room = |last_activity: jiff::Timestamp| {
        let mut room = empty_room();
        room.created_at = created_long_ago;
        room.last_activity = last_activity;
        let player_id = Uuid::new_v4();
        room.players.insert(
            player_id,
            PlayerInfo {
                id: player_id,
                name: "P".to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: Some(last_activity),
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: "us-east-1".to_string(),
                game_data_codecs: None,
                game_data_format: None,
            },
        );
        room
    };
    let spectator_room = |last_activity: jiff::Timestamp| {
        let mut room = empty_room();
        room.created_at = created_long_ago;
        room.last_activity = last_activity;
        let spectator_id = Uuid::new_v4();
        room.spectators.insert(
            spectator_id,
            SpectatorInfo {
                id: spectator_id,
                name: "Watcher".to_string(),
                connected_at: Some(last_activity),
                sender_index: None,
                game_data_codecs: None,
                game_data_format: None,
            },
        );
        room
    };

    let cases: Vec<(Room, bool, &str)> = vec![
        (
            {
                let mut room = empty_room();
                room.created_at = created_long_ago;
                room.last_activity = now;
                room
            },
            false,
            "freshly-emptied long-lived room: survives off fresh last_activity, \
             not the stale creation time",
        ),
        (
            {
                let mut room = empty_room();
                room.created_at = created_long_ago;
                room.last_activity = now - empty;
                room
            },
            false,
            "empty room exactly at empty_timeout: boundary is strict",
        ),
        (
            {
                let mut room = empty_room();
                room.created_at = created_long_ago;
                room.last_activity = now - empty - jiff::SignedDuration::from_secs(1);
                room
            },
            true,
            "empty room past empty_timeout from the last departure: reaped",
        ),
        (
            player_room(now),
            false,
            "active room with fresh activity: alive",
        ),
        (
            player_room(now - inactive),
            false,
            "occupied room exactly at inactive_timeout: boundary is strict",
        ),
        (
            player_room(now - inactive - jiff::SignedDuration::from_secs(1)),
            true,
            "occupied room past inactive_timeout: reaped",
        ),
        (
            spectator_room(now - inactive),
            false,
            "spectator-only room is occupied: inactive_timeout, boundary strict",
        ),
        (
            spectator_room(now - inactive - jiff::SignedDuration::from_secs(1)),
            true,
            "spectator-only room past inactive_timeout: reaped",
        ),
    ];

    for (room, expected_expired, description) in cases {
        assert_eq!(
            room.is_expired_at(now, empty, inactive),
            expected_expired,
            "{description}"
        );
    }
}

fn watcher(id: Uuid) -> SpectatorInfo {
    SpectatorInfo {
        id,
        name: "Watcher".to_string(),
        connected_at: Some(jiff::Timestamp::now()),
        sender_index: None,
        game_data_codecs: None,
        game_data_format: None,
    }
}

/// The spectator-cap contract behind `TOO_MANY_SPECTATORS`: admissions are
/// allowed strictly below the configured maximum (`<`, never `<=`), a full
/// room refuses without mutating its roster, an uncapped room always
/// admits, and a departure frees exactly the seat it occupied.
#[test]
fn spectator_cap_admits_up_to_the_limit_and_frees_on_departure() {
    let mut room = empty_room();
    assert!(
        room.can_spectate(),
        "an uncapped room admits spectators unconditionally"
    );

    room.max_spectators = Some(2);
    let departed = Uuid::new_v4();
    assert!(room.add_spectator(watcher(Uuid::new_v4())));
    assert!(room.add_spectator(watcher(departed)));
    assert!(!room.can_spectate(), "a full room refuses new spectators");
    assert!(
        !room.add_spectator(watcher(Uuid::new_v4())),
        "refusal must not mutate the roster"
    );
    assert_eq!(room.get_spectators().len(), 2);

    room.remove_spectator(&departed);
    assert!(room.can_spectate(), "departure frees exactly one seat");
    assert!(room.add_spectator(watcher(departed)));
}

#[test]
fn join_password_credential_and_policy_are_data_driven() {
    let cases: &[(&str, Option<&str>, Option<&str>, bool)] = &[
        // (name, room password, presented password, admitted)
        ("open room admits a password-less join", None, None, true),
        // Issue #546: a password-carrying join states the intent to enter a
        // sealed room. When the code already exists as an open room, the room
        // under that code was created by someone else (the squat), so
        // seating the requester would deliver them to that room's authority.
        ("open room refuses a stray password", None, Some("x"), false),
        ("protected room refuses nothing", Some("pw"), None, false),
        (
            "protected room refuses wrong",
            Some("pw"),
            Some("wrong"),
            false,
        ),
        ("protected room admits match", Some("pw"), Some("pw"), true),
    ];
    for (name, room_password, presented, admitted) in cases {
        let mut room = Room::new(
            "game".to_string(),
            "POLICY".to_string(),
            4,
            true,
            "relay".to_string(),
        );
        room.password = room_password.map(RoomPasswordCredential::new);
        assert_eq!(room.admits_join_password(*presented), *admitted, "{name}");
    }

    // The hashed credential never round-trips to plaintext and verifies
    // constant-time (the API contract, exercised here for behavior).
    let credential = RoomPasswordCredential::new("hunter2");
    assert!(credential.matches("hunter2"));
    assert!(!credential.matches("Hunter2"));
    assert!(!credential.matches("hunter2 "));

    // SetRoomAccess payload validation.
    let valid: &[(&str, bool)] = &[
        ("non-empty", true),
        ("max length", true),
        ("empty", false),
        ("over max", false),
    ];
    let max = MAX_ROOM_PASSWORD_LENGTH;
    let payloads: &[(&str, &str)] = &[
        ("non-empty", "secret"),
        ("max length", &"a".repeat(max)),
        ("empty", ""),
        ("over max", &"a".repeat(max + 1)),
    ];
    for ((name, payload), (_, expected)) in payloads.iter().zip(valid.iter()) {
        assert_eq!(
            Room::is_valid_room_password(Some(payload)),
            *expected,
            "{name}"
        );
    }
    assert!(Room::is_valid_room_password(None));
}
