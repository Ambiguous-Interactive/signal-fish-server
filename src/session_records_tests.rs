use super::*;

fn room_fixture(room_id: RoomId, code: &str) -> Room {
    let creator = Uuid::new_v4();
    Room {
        id: room_id,
        code: code.to_string(),
        game_name: "test-game".to_string(),
        max_players: 4,
        supports_authority: true,
        players: {
            let mut players = std::collections::HashMap::new();
            players.insert(
                creator,
                crate::protocol::PlayerInfo {
                    id: creator,
                    name: "Creator".to_string(),
                    is_authority: true,
                    is_ready: false,
                    connected_at: None,
                    connection_info: None,
                    epoch: None,
                    seq: None,
                    sender_index: None,
                    region_id: "region-1".to_string(),
                    game_data_codecs: None,
                    game_data_format: None,
                },
            );
            players
        },
        authority_player: Some(creator),
        lobby_state: crate::protocol::LobbyState::Waiting,
        ready_players: Vec::new(),
        lobby_started_at: None,
        game_finalized_at: None,
        relay_type: "mesh".to_string(),
        region_id: "region-1".to_string(),
        application_id: Some(Uuid::nil()),
        created_at: jiff::Timestamp::now(),
        last_activity: jiff::Timestamp::now(),
        spectators: std::collections::HashMap::new(),
        max_spectators: None,
        password: None,
        banned_players: std::collections::HashSet::new(),
    }
}

fn active_record(records: &SessionRecords, room_id: RoomId) -> SessionRecord {
    records
        .active
        .get(&room_id)
        .map(|entry| entry.value().as_ref().clone())
        .expect("active record")
}

#[test]
fn created_record_carries_identity_and_creator_membership() {
    let records = SessionRecords::new();
    let room_id = Uuid::new_v4();
    records.record_created(&room_fixture(room_id, "ABC-def"), true);

    let record = active_record(&records, room_id);
    assert_eq!(record.room_id, room_id);
    assert_eq!(record.room_code, "ABC-def");
    assert_eq!(record.game_name, "test-game");
    assert_eq!(record.region_id, "region-1");
    assert_eq!(record.application_id, Some(Uuid::nil()));
    assert_eq!(record.max_players, 4);
    assert!(record.published);
    // The creator is the room's first member.
    assert_eq!(record.players_joined, 1);
    assert_eq!(record.players_left, 0);
    assert_eq!(record.spectators_joined, 0);
    assert_eq!(record.spectators_left, 0);
    assert_eq!(record.ended_at_ms, None);
    assert_eq!(record.close_reason, None);
}

#[test]
fn membership_and_spectator_counters_follow_add_and_remove_success() {
    let records = SessionRecords::new();
    let room_id = Uuid::new_v4();
    records.record_created(&room_fixture(room_id, "ABC"), true);

    records.record_player_joined(&room_id);
    records.record_spectator_joined(&room_id);
    records.record_player_left(&room_id);
    records.record_spectator_left(&room_id);
    let record = active_record(&records, room_id);
    assert_eq!(record.players_joined, 2);
    assert_eq!(record.players_left, 1);
    assert_eq!(record.spectators_joined, 1);
    assert_eq!(record.spectators_left, 1);
}

#[test]
fn publish_and_code_rotation_update_the_active_record() {
    let records = SessionRecords::new();
    let room_id = Uuid::new_v4();
    records.record_created(&room_fixture(room_id, "OLD"), false);
    assert!(!active_record(&records, room_id).published);

    records.record_published(&room_id);
    records.record_room_code_changed(&room_id, "NEW");
    let record = active_record(&records, room_id);
    assert!(record.published);
    assert_eq!(record.room_code, "NEW");
}

#[test]
fn closed_published_room_moves_to_the_completed_ring_with_reason() {
    let records = SessionRecords::new();
    let room_id = Uuid::new_v4();
    records.record_created(&room_fixture(room_id, "ABC"), true);
    records.record_closed(&room_id, SessionCloseReason::Expired);

    assert!(records.active.get(&room_id).is_none());
    let snapshot = records.snapshot();
    assert_eq!(snapshot.active_count, 0);
    assert_eq!(snapshot.completed_count, 1);
    let record = &snapshot.completed[0];
    assert_eq!(record.room_id, room_id);
    assert_eq!(record.close_reason, Some(SessionCloseReason::Expired));
    assert!(record.ended_at_ms.is_some());
}

#[test]
fn closed_unpublished_room_is_dropped_without_a_completed_record() {
    let records = SessionRecords::new();
    let room_id = Uuid::new_v4();
    records.record_created(&room_fixture(room_id, "ABC"), false);
    records.record_closed(&room_id, SessionCloseReason::Deleted);

    let snapshot = records.snapshot();
    assert_eq!(snapshot.active_count, 0);
    assert_eq!(snapshot.completed_count, 0);
    assert_eq!(
        snapshot.unpublished_dropped_total, 1,
        "the invisible drop must stay operator-visible as a counter"
    );
}

/// The wire shape is part of the contract: consumers scrape camelCase
/// keys, so a field rename here would silently break the surface.
#[test]
fn record_and_snapshot_serialize_camel_case_keys() {
    let records = SessionRecords::new();
    let room_id = Uuid::new_v4();
    let mut room = room_fixture(room_id, "ABC");
    room.created_at = jiff::Timestamp::now();
    records.record_created(&room, true);
    records.record_closed(&room_id, SessionCloseReason::Empty);

    let value = serde_json::to_value(records.snapshot()).expect("snapshot serializes");
    let record = &value["completed"][0];
    for key in [
        "roomId",
        "roomCode",
        "gameName",
        "applicationId",
        "regionId",
        "maxPlayers",
        "createdAtMs",
        "endedAtMs",
        "closeReason",
        "published",
        "playersJoined",
        "playersLeft",
        "spectatorsJoined",
        "spectatorsLeft",
        "protocolVersions",
        "gameDataEncodings",
        "gameDataMessages",
        "relayBytes",
        "authorityTransfers",
        "p2pEstablished",
        "relayFallback",
        "turnCredentialsIssued",
        "seq",
    ] {
        assert!(
            record.get(key).is_some(),
            "missing camelCase wire key `{key}` in {record}"
        );
    }
    let envelope_keys = [
        "active",
        "completed",
        "activeCount",
        "completedCount",
        "completedCap",
        "completedDroppedTotal",
        "unpublishedDroppedTotal",
    ];
    for key in envelope_keys {
        assert!(value.get(key).is_some(), "missing envelope key `{key}`");
    }
}

#[test]
fn completed_ring_drops_the_oldest_and_counts_every_drop() {
    let records = SessionRecords::new();
    for _ in 0..(SESSION_RECORDS_COMPLETED_CAP + 3) {
        let room_id = Uuid::new_v4();
        records.record_created(&room_fixture(room_id, "ABC"), true);
        records.record_closed(&room_id, SessionCloseReason::Deleted);
    }

    let snapshot = records.snapshot();
    assert_eq!(snapshot.completed_count, SESSION_RECORDS_COMPLETED_CAP);
    assert_eq!(snapshot.completed_cap, SESSION_RECORDS_COMPLETED_CAP);
    assert_eq!(snapshot.completed_dropped_total, 3);
    // Newest first: the last closed room leads the list.
    let newest = &snapshot.completed[0];
    let oldest = &snapshot.completed[SESSION_RECORDS_COMPLETED_CAP - 1];
    assert!(newest.ended_at_ms >= oldest.ended_at_ms);
}

#[test]
#[cfg_attr(miri, ignore)]
/// Check storage reuse and exact cursor/loss accounting across repeated rollovers.
fn completed_ring_rollover_preserves_storage_and_cursor_accounting() {
    let records = SessionRecords::new();
    for index in 0..SESSION_RECORDS_COMPLETED_CAP {
        let room_id = Uuid::from_u128(index as u128);
        records.record_created(&room_fixture(room_id, "ROOM"), true);
        records.record_closed(&room_id, SessionCloseReason::Deleted);
    }
    let filled_capacity = records.completed.lock().unwrap().capacity();
    for index in 0..=SESSION_RECORDS_COMPLETED_CAP {
        let room_id = Uuid::from_u128((SESSION_RECORDS_COMPLETED_CAP + index) as u128);
        records.record_created(&room_fixture(room_id, "ROOM"), true);
        records.record_closed(&room_id, SessionCloseReason::Expired);
        assert_eq!(
            records.completed.lock().unwrap().capacity(),
            filled_capacity,
            "rollover must reuse the filled ring storage, at index {index}"
        );
    }
    let snapshot = records.snapshot();
    assert_eq!(snapshot.completed_count, SESSION_RECORDS_COMPLETED_CAP);
    assert_eq!(
        snapshot.completed_dropped_total,
        SESSION_RECORDS_COMPLETED_CAP as u64 + 1
    );
    let sequences: Vec<_> = snapshot.completed.iter().map(|record| record.seq).collect();
    let expected: Vec<_> = (SESSION_RECORDS_COMPLETED_CAP as u64 + 2
        ..=2 * SESSION_RECORDS_COMPLETED_CAP as u64 + 1)
        .rev()
        .map(Some)
        .collect();
    assert_eq!(sequences, expected);
    assert_eq!(
        snapshot.completed.first().unwrap().room_id,
        Uuid::from_u128(2 * SESSION_RECORDS_COMPLETED_CAP as u128)
    );
    assert_eq!(
        snapshot.completed.last().unwrap().room_id,
        Uuid::from_u128(SESSION_RECORDS_COMPLETED_CAP as u128 + 1)
    );
    println!(
        "SESSION_RING_STORAGE capacity={filled_capacity} bytes={}",
        filled_capacity * std::mem::size_of::<SessionRecord>()
    );
}

/// Regression for #1353: close and snapshot share one transition boundary.
#[test]
#[cfg_attr(miri, ignore)]
/// Pause the capture boundary and check concurrent closure with empty and full rings.
fn snapshot_close_transition_never_lists_one_room_twice() {
    for completed_count in [0, SESSION_RECORDS_COMPLETED_CAP] {
        let records = std::sync::Arc::new(SessionRecords::new());
        for _ in 0..completed_count {
            let completed_id = Uuid::new_v4();
            records.record_created(&room_fixture(completed_id, "OLD"), true);
            records.record_closed(&completed_id, SessionCloseReason::Deleted);
        }
        let room_id = Uuid::new_v4();
        records.record_created(&room_fixture(room_id, "ROOM"), true);
        let pause = std::sync::Arc::new(std::sync::Barrier::new(2));
        *records.snapshot_pause_for_test.lock().unwrap() = Some(pause.clone());
        let snapshot_records = records.clone();
        let snapshot = std::thread::spawn(move || snapshot_records.snapshot());
        pause.wait();
        let transition_fenced = matches!(
            records.completed.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        );
        let close_records = records.clone();
        let (started_sender, started_receiver) = std::sync::mpsc::channel();
        let close = std::thread::spawn(move || {
            started_sender.send(()).unwrap();
            close_records.record_closed(&room_id, SessionCloseReason::Deleted);
        });
        started_receiver.recv().unwrap();
        pause.wait();
        let snapshot = snapshot.join().unwrap();
        close.join().unwrap();
        assert!(
            !snapshot.active.iter().any(|active| snapshot
                .completed
                .iter()
                .any(|completed| active.room_id == completed.room_id)),
            "a room must not be active and completed in one snapshot: {snapshot:?}"
        );
        assert!(
            transition_fenced,
            "capture must hold the close transition boundary"
        );
        assert_eq!(snapshot.active_count, 1);
        assert_eq!(snapshot.completed_count, completed_count);
        assert_eq!(snapshot.completed_dropped_total, 0);
        let next = records.snapshot_view(Some(completed_count as u64), None);
        assert_eq!(next.active_count, 0);
        assert_eq!(next.completed_count, 1);
        assert_eq!(next.completed[0].room_id, room_id);
        assert_eq!(next.completed[0].seq, Some(completed_count as u64 + 1));
        assert_eq!(next.completed_dropped_total, u64::from(completed_count > 0));
    }
}

/// The structural caps must compose inside the response byte budget: a
/// full completed ring plus a full active response cap of
/// worst-case-sized records serializes within the `/metrics/sessions`
/// budget. Without this pin, raising either cap independently silently
/// turns every scrape into the truncation marker.
// This full-capacity serialization workload checks a byte budget, not a
// memory-safety property. On main, Miri's remaining lane spent over 18
// minutes here before its 45-minute job timeout (run 38105255789).
// Keep the full workload in native/ASan tests; ordinary record/snapshot
// tests still exercise the same safe serialization path under Miri.
#[test]
#[cfg_attr(miri, ignore)]
fn full_caps_of_worst_case_records_fit_the_response_budget() {
    let records = SessionRecords::new();
    let worst_case_room = || {
        let mut room = room_fixture(Uuid::new_v4(), &"C".repeat(64));
        room.game_name = "G".repeat(64);
        room.region_id = "R".repeat(64);
        room
    };
    // A worst-case record also carries full per-record sets (the
    // encodings serialize as string arrays, the versions as a number
    // array), not just the identity strings.
    let stamp_worst_case_sets = |records: &SessionRecords, room_id: RoomId| {
        let mut record = records.active.get_mut(&room_id).expect("active record");
        for encoding in ["json", "message_pack", "rkyv", "protobuf"] {
            record.game_data_encodings.insert(encoding.to_string());
        }
        record.protocol_versions.insert(u16::MIN);
        record.protocol_versions.insert(u16::MAX);
    };

    for _ in 0..SESSION_RECORDS_COMPLETED_CAP {
        let room = worst_case_room();
        records.record_created(&room, true);
        stamp_worst_case_sets(&records, room.id);
        records.record_closed(&room.id, SessionCloseReason::Deleted);
    }
    for _ in 0..SESSION_RECORDS_ACTIVE_RESPONSE_CAP {
        let room = worst_case_room();
        records.record_created(&room, true);
        stamp_worst_case_sets(&records, room.id);
    }

    let bytes = serde_json::to_vec(&records.snapshot()).expect("snapshot serializes");
    let serialized = bytes.len();
    assert!(
        serialized <= SESSIONS_RESPONSE_MAX_BYTES,
        "full caps of worst-case records must fit the response budget: \
             {serialized} bytes > {SESSIONS_RESPONSE_MAX_BYTES}"
    );
}

#[test]
fn snapshot_orders_active_records_deterministically() {
    let records = SessionRecords::new();
    let ids: Vec<RoomId> = (0..8).map(|_| Uuid::new_v4()).collect();
    for (index, room_id) in ids.iter().enumerate() {
        let room = room_fixture(*room_id, "ABC");
        records.record_created(&room, true);
        // Same timestamp within each pair: only the id tie-break orders.
        records.active.get_mut(room_id).unwrap().created_at_ms = index as u64 / 4;
    }

    let snapshot = records.snapshot();
    let mut keys: Vec<(u64, RoomId)> = snapshot
        .active
        .iter()
        .map(|record| (record.created_at_ms, record.room_id))
        .collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let listed: Vec<(u64, RoomId)> = snapshot
        .active
        .iter()
        .map(|record| (record.created_at_ms, record.room_id))
        .collect();
    assert_eq!(listed, keys, "active records must be listed oldest-first");
}

#[test]
fn game_data_frames_accumulate_bytes_and_distinct_encodings() {
    let records = SessionRecords::new();
    let room_id = Uuid::new_v4();
    records.record_created(&room_fixture(room_id, "ABC"), true);

    records.record_game_data(&room_id, 96, "json");
    records.record_game_data(&room_id, 128, "message_pack");
    records.record_game_data(&room_id, 32, "json");
    let record = active_record(&records, room_id);
    assert_eq!(record.game_data_messages, 3);
    assert_eq!(record.relay_bytes, 96 + 128 + 32);
    assert_eq!(
        record.game_data_encodings.into_iter().collect::<Vec<_>>(),
        vec!["json".to_string(), "message_pack".to_string()],
        "encodings must be a sorted distinct set"
    );
}

#[test]
fn member_protocol_versions_form_a_sorted_distinct_add_only_set() {
    let records = SessionRecords::new();
    let room_id = Uuid::new_v4();
    records.record_created(&room_fixture(room_id, "ABC"), true);

    records.record_member_protocol_version(&room_id, 3);
    records.record_member_protocol_version(&room_id, 2);
    records.record_member_protocol_version(&room_id, 3);
    let record = active_record(&records, room_id);
    assert_eq!(
        record.protocol_versions.into_iter().collect::<Vec<_>>(),
        vec![2, 3],
        "versions must be a sorted distinct set"
    );
}

#[test]
fn authority_transport_and_turn_counters_accumulate_per_session() {
    let records = SessionRecords::new();
    let room_id = Uuid::new_v4();
    records.record_created(&room_fixture(room_id, "ABC"), true);

    records.record_authority_transfer(&room_id);
    records.record_authority_transfer(&room_id);
    records.record_p2p_established(&room_id);
    records.record_relay_fallback(&room_id);
    records.record_relay_fallback(&room_id);
    // Zero-count issuance calls are no-ops (callers forward totals).
    records.record_turn_credentials(&room_id, 0);
    records.record_turn_credentials(&room_id, 5);
    let record = active_record(&records, room_id);
    assert_eq!(record.authority_transfers, 2);
    assert_eq!(record.p2p_established, 1);
    assert_eq!(record.relay_fallback, 2);
    assert_eq!(record.turn_credentials_issued, 5);
}

#[test]
fn attribution_for_an_unknown_room_is_a_no_op() {
    let records = SessionRecords::new();
    let missing = Uuid::new_v4();
    records.record_game_data(&missing, 10, "json");
    records.record_member_protocol_version(&missing, 3);
    records.record_authority_transfer(&missing);
    records.record_p2p_established(&missing);
    records.record_relay_fallback(&missing);
    records.record_turn_credentials(&missing, 2);
    assert_eq!(records.snapshot().active_count, 0);
}

/// The completion sequence is stamped in ring-insertion order so a
/// `?since=` cursor over the completed list is gapless within the ring's
/// retention window, and active records carry no sequence yet.
#[test]
fn completed_records_carry_monotonic_cursor_sequences() {
    let records = SessionRecords::new();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    records.record_created(&room_fixture(first, "AAA"), true);
    records.record_created(&room_fixture(second, "BBB"), true);

    let active = records.snapshot();
    assert!(active.active[0].seq.is_none(), "active records have no seq");

    records.record_closed(&second, SessionCloseReason::Deleted);
    records.record_closed(&first, SessionCloseReason::Empty);
    let snapshot = records.snapshot();
    let (second_seq, first_seq) = (snapshot.completed[0].seq, snapshot.completed[1].seq);
    assert!(
        second_seq > first_seq,
        "sequences follow completion order, not creation order: \
             second {second_seq:?} must exceed first {first_seq:?}"
    );
    assert!(first_seq.unwrap() < second_seq.unwrap());
}

/// The `?applicationId=` view restricts both lists to one application's
/// rooms and recomputes the envelope counts for the filtered view; the
/// process-lifetime drop counters stay global.
#[test]
fn application_view_restricts_both_lists_and_recomputes_counts() {
    let records = SessionRecords::new();
    let app_a = Uuid::new_v4();
    let app_b = Uuid::new_v4();
    let owned = Uuid::new_v4();
    let mut owned_room = room_fixture(owned, "OWN");
    owned_room.application_id = Some(app_a);
    let unowned = Uuid::new_v4();
    records.record_created(&owned_room, true);
    records.record_created(&room_fixture(unowned, "UNO"), true);
    // One completed record per application.
    records.record_closed(&owned, SessionCloseReason::Deleted);
    let closed_b = Uuid::new_v4();
    let mut closed_room = room_fixture(closed_b, "CLB");
    closed_room.application_id = Some(app_b);
    records.record_created(&closed_room, true);
    records.record_closed(&closed_b, SessionCloseReason::Deleted);

    let view = records.snapshot_view(None, Some(app_a));
    // Only the app-owned rooms match; the unowned room (and any other
    // application's rooms) stay out of the view.
    assert!(
        view.active
            .iter()
            .all(|record| record.application_id == Some(app_a)),
        "the active view must carry only the requested application's rooms"
    );
    assert!(view
        .completed
        .iter()
        .all(|r| r.application_id == Some(app_a)));
    assert_eq!(view.active_count, 0);
    assert_eq!(view.completed_count, 1);
    // Global counters are never filtered.
    assert_eq!(view.completed_dropped_total, 0);

    let empty_view = records.snapshot_view(None, Some(app_b));
    assert_eq!(empty_view.active_count, 0);
    assert_eq!(empty_view.completed_count, 1);
}

/// The `?since=` cursor filters only the completed list, keeps records
/// strictly above the cursor, and leaves the active snapshot untouched.
#[test]
fn since_cursor_filters_only_completed_records_above_the_cursor() {
    let records = SessionRecords::new();
    let active_id = Uuid::new_v4();
    records.record_created(&room_fixture(active_id, "ACT"), true);
    let mut seqs = Vec::new();
    for code in ["C1", "C2", "C3"] {
        let room_id = Uuid::new_v4();
        records.record_created(&room_fixture(room_id, code), true);
        records.record_closed(&room_id, SessionCloseReason::Deleted);
        seqs.push(
            records
                .snapshot()
                .completed
                .iter()
                .find(|record| record.room_code == code)
                .and_then(|record| record.seq)
                .expect("completed record carries its sequence"),
        );
    }
    seqs.sort();

    let view = records.snapshot_view(Some(seqs[1]), None);
    // Completed keeps only the sequences strictly above the cursor;
    // the active record is a live snapshot and is unaffected.
    assert_eq!(view.completed_count, 1);
    assert_eq!(view.completed[0].seq, Some(seqs[2]));
    assert_eq!(
        view.active.iter().map(|r| r.room_id).collect::<Vec<_>>(),
        vec![active_id]
    );
    // Cursor zero keeps every completed record.
    assert_eq!(records.snapshot_view(Some(0), None).completed_count, 3);
}

#[test]
fn combined_views_preserve_record_order_and_global_counters() {
    let records = SessionRecords::new();
    let app = Uuid::from_u128(100);
    let other_app = Uuid::from_u128(200);
    for index in 1..=6 {
        let mut room = room_fixture(Uuid::from_u128(index), "ROOM");
        room.created_at = jiff::Timestamp::from_millisecond(0).expect("epoch");
        room.application_id = match index {
            1 | 4 => Some(app),
            2 | 5 => Some(other_app),
            _ => None,
        };
        records.record_created(&room, true);
        if index >= 4 {
            records.record_closed(&room.id, SessionCloseReason::Deleted);
        }
    }
    let hidden = room_fixture(Uuid::from_u128(7), "HIDDEN");
    records.record_created(&hidden, false);
    records.record_closed(&hidden.id, SessionCloseReason::Deleted);

    let cases = [
        (None, None, vec![1, 2, 3], vec![6, 5, 4]),
        (None, Some(app), vec![1], vec![4]),
        (Some(1), Some(app), vec![1], vec![]),
        (Some(1), Some(other_app), vec![2], vec![5]),
        (Some(2), None, vec![1, 2, 3], vec![6]),
        (Some(u64::MAX), None, vec![1, 2, 3], vec![]),
        (Some(0), Some(Uuid::nil()), vec![], vec![]),
    ];
    for (since, application_id, active, completed) in cases {
        let view = records.snapshot_view(since, application_id);
        let context = format!("since={since:?}, application_id={application_id:?}");
        assert_eq!(view.active_count, active.len(), "{context}");
        assert_eq!(view.completed_count, completed.len(), "{context}");
        assert_eq!(
            view.active
                .iter()
                .map(|r| r.room_id.as_u128())
                .collect::<Vec<_>>(),
            active,
            "{context}"
        );
        assert_eq!(
            view.completed
                .iter()
                .map(|r| r.room_id.as_u128())
                .collect::<Vec<_>>(),
            completed,
            "{context}"
        );
        assert_eq!(view.unpublished_dropped_total, 1, "{context}");
        assert_eq!(view.completed_dropped_total, 0, "{context}");
    }
}

#[test]
#[cfg_attr(miri, ignore)]
fn response_snapshot_matches_full_view_prefix_and_counts() {
    let records = SessionRecords::new();
    let app = Uuid::from_u128(100);
    for index in (0..1100).rev() {
        let mut room = room_fixture(Uuid::from_u128(index), "ROOM");
        room.created_at =
            jiff::Timestamp::from_millisecond((index % 7) as i64).expect("fixture timestamp");
        room.application_id = (index % 2 == 0).then_some(app);
        records.record_created(&room, true);
        if index % 11 == 0 {
            records.record_closed(&room.id, SessionCloseReason::Deleted);
        }
    }
    for application_id in [None, Some(app), Some(Uuid::nil())] {
        for since in [None, Some(0), Some(50), Some(u64::MAX)] {
            let full = records.snapshot_view(since, application_id);
            for limit in [0, 1, 17, SESSION_RECORDS_ACTIVE_RESPONSE_CAP, usize::MAX] {
                let limited = records.snapshot_with_active_limit(since, application_id, limit);
                if limit != usize::MAX {
                    assert!(
                        limited.active.capacity() <= limit.max(4).next_power_of_two(),
                        "limit={limit}: retained capacity {}",
                        limited.active.capacity()
                    );
                }
                let mut expected = serde_json::to_value(&full).expect("full view");
                expected["active"].as_array_mut().unwrap().truncate(limit);
                assert_eq!(
                    serde_json::to_value(limited).unwrap(),
                    expected,
                    "application={application_id:?}, since={since:?}, limit={limit}"
                );
            }
            let response = records.response_snapshot(since, application_id);
            assert_eq!(response.active_count, full.active_count);
            assert_eq!(
                response.active.len(),
                full.active.len().min(SESSION_RECORDS_ACTIVE_RESPONSE_CAP)
            );
        }
    }
}

#[test]
#[ignore = "isolated session snapshot scan profile with trace timing"]
/// Measure capped, uncapped and zero-match scans over 10,000 active records.
fn session_snapshot_scan_duration_profile() {
    let records = SessionRecords::new();
    for index in 0..10_000 {
        records.record_created(&room_fixture(Uuid::from_u128(index), "ROOM"), true);
    }
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .without_time()
        .with_ansi(false)
        .with_test_writer()
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);
    for application_id in [None, Some(Uuid::from_u128(1))] {
        for active_limit in [SESSION_RECORDS_ACTIVE_RESPONSE_CAP, usize::MAX] {
            for _ in 0..5 {
                let snapshot =
                    records.snapshot_with_active_limit(None, application_id, active_limit);
                let expected_count = if application_id.is_none() { 10_000 } else { 0 };
                assert_eq!(snapshot.active_count, expected_count);
                assert_eq!(snapshot.active.len(), expected_count.min(active_limit));
                std::hint::black_box(snapshot);
            }
        }
    }
}

#[test]
#[ignore = "isolated session response materialization profile; run in a fresh process"]
fn session_response_materialization_profile() {
    let records = SessionRecords::new();
    for index in 0..10_000 {
        let room = room_fixture(Uuid::from_u128(index), "ROOM");
        records.record_created(&room, true);
    }
    let snapshot = if std::env::var_os("SESSION_RESPONSE_SNAPSHOT_BASELINE").is_some() {
        let mut snapshot = records.snapshot();
        snapshot
            .active
            .truncate(SESSION_RECORDS_ACTIVE_RESPONSE_CAP);
        snapshot
    } else if std::env::var_os("SESSION_RESPONSE_LEGACY").is_some() {
        records.snapshot()
    } else {
        records.response_snapshot(None, None)
    };
    println!(
        "SESSION_SNAPSHOT_PROFILE active={} count={} capacity={} record_storage_bytes={}",
        snapshot.active.len(),
        snapshot.active_count,
        snapshot.active.capacity(),
        snapshot.active.capacity() * std::mem::size_of::<SessionRecord>()
    );
    let mut value = serde_json::to_value(&snapshot).unwrap();
    let materialized_records = value["active"].as_array().unwrap().len();
    let materialized_bytes = serde_json::to_vec(&value).unwrap().len();
    value["active"]
        .as_array_mut()
        .unwrap()
        .truncate(SESSION_RECORDS_ACTIVE_RESPONSE_CAP);
    assert_eq!(value["activeCount"], 10_000);
    assert_eq!(
        value["active"].as_array().unwrap().len(),
        SESSION_RECORDS_ACTIVE_RESPONSE_CAP
    );
    println!("SESSION_RESPONSE_PROFILE records={materialized_records} bytes={materialized_bytes}");
    std::hint::black_box((snapshot, value));
}
