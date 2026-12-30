use super::*;
use crate::protocol::binary::json_payload_depth_within;
use crate::protocol::{
    decode_v3_binary_game_data, ConnectionInfo, LobbyState, PlayerInfo, ReconnectedPayload,
    ReplayStatus, RoomId, ServerMessage, SpectatorInfo, SpectatorJoinedPayload,
    V3BinaryGameDataFrame as DecodedV3BinaryGameDataFrame,
};
use jiff::Timestamp;
use serde::{Deserialize, Serializer};
use uuid::Uuid;

/// #2057: the writer withholds a codec frame for a recipient without the
/// codec first, then for a format mismatch, then at the stream barrier.
#[test]
fn codec_withhold_reason_applies_codec_format_then_barrier() {
    use crate::protocol::compact::{
        CompactCodecRelay, CompactCodecSection, GameDataCodec, GameDataCodecSet,
    };

    let stream = CompactCodecRelay {
        section: CompactCodecSection::new(GameDataCodec::ZstdStream),
        stream_basis: Some(4),
    };
    let codec_recipient = RecipientWireProfile {
        v3: true,
        format: GameDataEncoding::MessagePack,
        compact: true,
        codecs: GameDataCodecSet::all(),
    };
    let mp = GameDataEncoding::MessagePack;
    assert_eq!(
        codec_withhold_reason(stream, mp, codec_recipient, Some(4)),
        None
    );
    assert_eq!(
        codec_withhold_reason(stream, mp, codec_recipient, Some(5)),
        Some(CodecWithholdReason::Barrier)
    );
    assert_eq!(
        codec_withhold_reason(stream, GameDataEncoding::Json, codec_recipient, Some(5)),
        Some(CodecWithholdReason::Format)
    );
    for recipient in [
        RecipientWireProfile {
            v3: false,
            ..codec_recipient
        },
        RecipientWireProfile {
            compact: false,
            ..codec_recipient
        },
        RecipientWireProfile {
            codecs: GameDataCodecSet::EMPTY.with(GameDataCodec::Zstd),
            ..codec_recipient
        },
    ] {
        assert_eq!(
            codec_withhold_reason(stream, GameDataEncoding::Json, recipient, Some(5)),
            Some(CodecWithholdReason::Codec),
            "{recipient:?}"
        );
    }

    let zstd = CompactCodecRelay {
        section: CompactCodecSection::new(GameDataCodec::Zstd),
        stream_basis: None,
    };
    let zstd_only = RecipientWireProfile {
        codecs: GameDataCodecSet::EMPTY.with(GameDataCodec::Zstd),
        ..codec_recipient
    };
    assert_eq!(codec_withhold_reason(zstd, mp, zstd_only, None), None);

    assert_eq!(
        codec_withhold_text(CodecWithholdReason::Codec, stream),
        "this connection did not negotiate codec zstd_stream"
    );
    assert_eq!(
        codec_withhold_text(CodecWithholdReason::Format, zstd),
        "the zstd frame encoding is not this connection's game data format"
    );
    assert_eq!(
            codec_withhold_text(CodecWithholdReason::Barrier, stream),
            "this connection joined after the sender's last zstd_stream stream reset; wait for the next reset"
        );
}

#[test]
fn spectator_codec_profile_is_found_and_stripped() {
    let mut spectator = SpectatorInfo {
        id: Uuid::from_u128(5),
        name: "watcher".into(),
        connected_at: Some(Timestamp::UNIX_EPOCH),
        sender_index: None,
        game_data_codecs: None,
        game_data_format: None,
    };
    assert!(!spectator_has_codec_profile(&spectator));
    for field in 0..3 {
        let mut with_one = spectator.clone();
        match field {
            0 => with_one.sender_index = Some(0),
            1 => {
                with_one.game_data_codecs = Some(crate::protocol::compact::GameDataCodecSet::EMPTY);
            }
            _ => with_one.game_data_format = Some(GameDataEncoding::Json),
        }
        assert!(spectator_has_codec_profile(&with_one), "field {field}");
    }
    spectator.sender_index = Some(7);
    spectator.game_data_codecs = Some(crate::protocol::compact::GameDataCodecSet::all());
    spectator.game_data_format = Some(GameDataEncoding::MessagePack);
    strip_spectator_codec_profile(&mut spectator);
    assert!(!spectator_has_codec_profile(&spectator));
}

#[test]
fn player_event_projection_preserves_exact_wire_and_optional_fields() {
    for supports_v3 in [false, true] {
        for info in [
            None,
            Some(ConnectionInfo::Direct {
                host: "192.0.2.1".into(),
                port: 7777,
            }),
            Some(ConnectionInfo::Custom {
                data: serde_json::json!({"null": null, "array": [1, true, "魚"]}),
            }),
        ] {
            for (epoch, seq) in [
                (None, None),
                (Some(0), None),
                (None, Some(0)),
                (Some(7), Some(19)),
            ] {
                let player = PlayerInfo {
                    id: uuid::Uuid::from_u128(1),
                    name: "Player 魚\n\"".into(),
                    is_authority: true,
                    is_ready: false,
                    connected_at: info.as_ref().map(|_| jiff::Timestamp::UNIX_EPOCH),
                    connection_info: info.clone().map(Box::new),
                    epoch,
                    seq,
                    region_id: "internal".into(),
                    sender_index: None,
                    game_data_codecs: None,
                    game_data_format: None,
                };
                let mut expected_player = player.clone();
                if supports_v3 {
                    strip_player_v2_only_snapshot_metadata(&mut expected_player);
                } else {
                    expected_player.epoch = None;
                    expected_player.seq = None;
                }
                let mut cases = vec![(
                    ServerMessage::PlayerJoined {
                        player: player.clone(),
                    },
                    ServerMessage::PlayerJoined {
                        player: expected_player.clone(),
                    },
                )];
                for has_player in [false, true] {
                    cases.push((
                        ServerMessage::PlayerReconnected {
                            player_id: player.id,
                            epoch,
                            player: has_player.then(|| Box::new(player.clone())),
                            sender_index: None,
                        },
                        ServerMessage::PlayerReconnected {
                            player_id: player.id,
                            epoch: supports_v3.then_some(epoch).flatten(),
                            player: has_player.then(|| Box::new(expected_player.clone())),
                            sender_index: None,
                        },
                    ));
                }
                for (source, expected) in cases {
                    let expected = serde_json::to_string(&expected).unwrap();
                    let frame =
                        materialize_player_event_frame(&source, supports_v3, expected.len())
                            .unwrap();
                    assert_eq!(
                        frame.to_text().unwrap(),
                        expected,
                        "v3={supports_v3} source={source:?}"
                    );
                    assert!(matches!(
                        materialize_player_event_frame(&source, supports_v3, expected.len() - 1),
                        Err(SendMessageError::MessageTooLarge { .. })
                    ));
                }
            }
        }
    }
    assert!(matches!(
        materialize_player_event_frame(&ServerMessage::Pong, true, 1024),
        Err(SendMessageError::Materialization)
    ));
}

/// One fixarray marker per byte is the densest legal nesting: a payload
/// under the 64 KiB frame cap can request ~65k decoder recursion levels.
/// The guard must refuse it before any recursive decode. The probe runs
/// on a small stack so a guard regression fails loudly here (stack
/// overflow abort) instead of silently re-exposing the decode path; the
/// refusal itself needs only constant stack. The spawn falls back to a
/// larger stack under pathological thread limits: even 2 MiB aborts on a
/// regression, so the pin stays loud either way.
#[test]
fn over_deep_message_pack_is_refused_before_decoder_recursion() {
    let deep = vec![0x91u8; 60_000];
    let spawn_probe = |stack: usize, payload: Vec<u8>| {
        std::thread::Builder::new()
            .stack_size(stack)
            .spawn(move || decode_binary_to_json(GameDataEncoding::MessagePack, &payload))
    };
    let handle = spawn_probe(256 * 1024, deep.clone())
        .or_else(|_| spawn_probe(2 * 1024 * 1024, deep))
        .expect("probe thread spawns");
    let result = handle.join().expect("decode thread must not abort");
    let error = result.expect_err("over-deep MessagePack must be refused");
    assert!(
        error.contains("nesting exceeds"),
        "expected the depth-limit refusal, got: {error}"
    );
}

/// The JSON conversion of a binary payload refuses a
/// `$serde_json::private::RawValue` key at every position, for both
/// encodings (#1960). The recipient gets an `unsupported_format` gap.
/// serde_json 1.0.154 decoded each nested key with a new recursion limit,
/// so enough layers overflowed the stack (#1958).
#[test]
fn binary_conversion_refuses_raw_value_keys_at_every_position() {
    #[derive(serde::Serialize)]
    struct Probe<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        before: Option<u8>,
        #[serde(rename = "$serde_json::private::RawValue")]
        key: &'a str,
    }
    let nested = serde_json::to_string(&Probe {
        before: None,
        key: "[1]",
    })
    .expect("encode one layer");
    for before in [None, Some(1)] {
        for key in ["[1]", "not json", nested.as_str()] {
            let probe = Probe { before, key };
            for (encoding, payload) in [
                (
                    GameDataEncoding::MessagePack,
                    rmp_serde::to_vec_named(&probe).expect("encode MessagePack"),
                ),
                (
                    GameDataEncoding::Json,
                    serde_json::to_vec(&probe).expect("encode JSON"),
                ),
            ] {
                let refused = decode_binary_to_json(encoding, &payload);
                assert!(
                    refused
                        .as_ref()
                        .is_err_and(|error| error.contains("serde_json private key")),
                    "{encoding:?} before={before:?} key={key}: got {refused:?}"
                );
            }
        }
    }
}

/// #2202: binary-to-JSON conversion uses the text relay payload depth (125
/// containers inside the two-container `GameData` envelope), so every emitted
/// JSON frame stays inside serde_json's 128-container recursion limit.
#[test]
fn binary_json_fallback_respects_the_text_relay_payload_depth() {
    const PAYLOAD_DEPTH: usize = 125;
    let msgpack_chain = |levels: usize| {
        let mut wire = vec![0x91u8; levels];
        wire.push(0xc0);
        wire
    };
    let json_chain =
        |levels: usize| format!("{}null{}", "[".repeat(levels), "]".repeat(levels)).into_bytes();
    let mut expected = serde_json::Value::Null;
    for _ in 0..PAYLOAD_DEPTH {
        expected = serde_json::Value::Array(vec![expected]);
    }

    for (encoding, at_limit, over_limit) in [
        (
            GameDataEncoding::MessagePack,
            msgpack_chain(PAYLOAD_DEPTH),
            msgpack_chain(PAYLOAD_DEPTH + 1),
        ),
        (
            GameDataEncoding::Json,
            json_chain(PAYLOAD_DEPTH),
            json_chain(PAYLOAD_DEPTH + 1),
        ),
    ] {
        let decoded = decode_binary_to_json(encoding, &at_limit)
            .unwrap_or_else(|error| panic!("{encoding:?} boundary refused: {error}"));
        assert_eq!(decoded, expected, "{encoding:?} boundary");

        let recipient_format = match encoding {
            GameDataEncoding::MessagePack => GameDataEncoding::Json,
            _ => GameDataEncoding::MessagePack,
        };
        let message = ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding,
            payload: Bytes::from(at_limit),
            seq: Some(1),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        let frame = materialize_game_data_frame(
            &message,
            true,
            recipient_format,
            BinaryFallbackPreflight::NotNeeded,
            None,
        )
        .expect("boundary fallback materializes");
        let wire = text_of(&frame);
        let parsed: ServerMessage = serde_json::from_str(wire)
            .unwrap_or_else(|error| panic!("{encoding:?} fallback frame did not parse: {error}"));
        assert!(matches!(parsed, ServerMessage::GameData { .. }));

        let error = decode_binary_to_json(encoding, &over_limit)
            .expect_err("a payload one container past the JSON relay depth must refuse");
        assert!(
            error.contains("125"),
            "{encoding:?} refusal must name the 125-level limit: {error}"
        );

        let message = ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding,
            payload: Bytes::from(over_limit),
            seq: Some(1),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        let preflight = preflight_binary_fallback(&message, recipient_format, None);
        assert!(
            matches!(
                preflight,
                BinaryFallbackPreflight::Undeliverable(reason) if reason.contains("125")
            ),
            "{encoding:?} over-limit preflight did not return an Undeliverable naming 125"
        );
    }

    // A duplicate member must not hide an over-limit value after the value
    // map keeps only the last member.
    let hidden = format!(
        "{{\"k\":{},\"k\":0}}",
        String::from_utf8(json_chain(PAYLOAD_DEPTH)).expect("JSON chain is UTF-8")
    );
    let error = decode_binary_to_json(GameDataEncoding::Json, hidden.as_bytes())
        .expect_err("a duplicate member must not hide an over-limit depth");
    assert!(error.contains("125"), "{error}");

    // Raw scanning counts objects and arrays and ignores brackets in strings.
    let object_chain =
        |levels: usize| format!("{}null{}", "{\"k\":".repeat(levels), "}".repeat(levels));
    assert!(json_payload_depth_within(
        object_chain(PAYLOAD_DEPTH).as_bytes(),
        PAYLOAD_DEPTH
    ));
    assert!(!json_payload_depth_within(
        object_chain(PAYLOAD_DEPTH + 1).as_bytes(),
        PAYLOAD_DEPTH
    ));
    assert!(json_payload_depth_within(br#"{"s":"\"[[[["}"#, 1));
}

/// #2204: MessagePack-to-JSON fallback accepts only one complete MessagePack
/// value. Trailing bytes must refuse the conversion with the existing
/// `unsupported_format` path, never silently drop the suffix for JSON
/// recipients while MessagePack recipients get the full payload.
#[test]
fn binary_json_fallback_refuses_message_pack_trailing_bytes() {
    let valid = rmp_serde::to_vec_named(&serde_json::json!({"x": 1}))
        .expect("encode valid MessagePack fixture");
    let mut value_with_suffix = valid.clone();
    value_with_suffix.push(0x79);
    let scalar_with_suffix = vec![0x79; 150];

    assert_eq!(
        decode_binary_to_json(GameDataEncoding::MessagePack, &valid)
            .expect("one complete MessagePack value still converts"),
        serde_json::json!({"x": 1})
    );
    for payload in [&value_with_suffix, &scalar_with_suffix] {
        let error = decode_binary_to_json(GameDataEncoding::MessagePack, payload)
            .expect_err("MessagePack trailing bytes must refuse conversion");
        assert!(
            error.contains("trailing bytes"),
            "refusal must name trailing bytes: {error}"
        );
    }

    let trailing_message = ServerMessage::GameDataBinary {
        from_player: player_a(),
        encoding: GameDataEncoding::MessagePack,
        payload: Bytes::from(value_with_suffix),
        seq: Some(1),
        epoch: Some(1),
        class: None,
        key: None,
        sender_index: None,
        codec: None,
    };
    for supports_v3 in [false, true] {
        let preflight = preflight_binary_fallback(&trailing_message, GameDataEncoding::Json, None);
        assert!(
            matches!(
                preflight,
                BinaryFallbackPreflight::Undeliverable(ref reason) if reason.contains("trailing bytes")
            ),
            "legacy fallback preflight must refuse trailing bytes"
        );
        for preflight in [
            BinaryFallbackPreflight::NotNeeded,
            preflight_binary_fallback(&trailing_message, GameDataEncoding::Json, None),
        ] {
            let result = materialize_game_data_frame(
                &trailing_message,
                supports_v3,
                GameDataEncoding::Json,
                preflight,
                None,
            );
            assert!(
                matches!(
                    result,
                    Err(GameDataMaterializationError::Undeliverable(ref reason))
                        if reason.contains("trailing bytes")
                ),
                "legacy fallback frame must refuse trailing bytes"
            );
        }
    }

    let cached = RelayFrameCache::for_message(&trailing_message).expect("binary fallback cache");
    for relay_cache in [None, Some(&cached)] {
        let preflight =
            preflight_binary_fallback(&trailing_message, GameDataEncoding::Json, relay_cache);
        assert!(
            matches!(
                preflight,
                BinaryFallbackPreflight::Undeliverable(ref reason) if reason.contains("trailing bytes")
            ),
            "cached and uncached preflight must refuse trailing bytes"
        );
    }
    assert!(
        matches!(
            cached.decoded_fallback.get(),
            Some(Err(reason)) if reason.contains("trailing bytes")
        ),
        "the shared fallback cache must retain the refusal"
    );

    let compact = compact_binary_message(
        GameDataEncoding::MessagePack,
        trailing_message_payload(),
        Some(crate::protocol::DeliveryClass::Latest),
        Some(7),
    );
    for preflight in [
        BinaryFallbackPreflight::NotNeeded,
        preflight_binary_fallback(&compact, GameDataEncoding::Json, None),
    ] {
        let result =
            materialize_compact_game_data_frame(&compact, GameDataEncoding::Json, preflight, None);
        assert!(
            matches!(
                result,
                Err(GameDataMaterializationError::Undeliverable(ref reason))
                    if reason.contains("trailing bytes")
            ),
            "compact fallback frame must refuse trailing bytes"
        );
    }
}

#[test]
fn binary_json_fallback_refuses_json_trailing_and_truncated_payloads() {
    assert_eq!(
        decode_binary_to_json(GameDataEncoding::Json, br#"{"x":1}"#)
            .expect("one complete JSON value still converts"),
        serde_json::json!({"x": 1})
    );
    for payload in [
        &br#"{"x":1} null"#[..],
        &br#"{"x":1} x"#[..],
        &br#"{"x":"#[..],
    ] {
        assert!(
            decode_binary_to_json(GameDataEncoding::Json, payload).is_err(),
            "invalid or trailing JSON must refuse conversion: {payload:?}"
        );
    }

    let trailing = compact_binary_message(
        GameDataEncoding::Json,
        br#"{"x":1} null"#.to_vec(),
        Some(crate::protocol::DeliveryClass::Latest),
        Some(7),
    );
    for preflight in [
        BinaryFallbackPreflight::NotNeeded,
        preflight_binary_fallback(&trailing, GameDataEncoding::MessagePack, None),
    ] {
        let result = materialize_game_data_frame(
            &trailing,
            true,
            GameDataEncoding::MessagePack,
            preflight,
            None,
        );
        assert!(
            matches!(result, Err(GameDataMaterializationError::Undeliverable(_))),
            "legacy fallback must refuse trailing JSON"
        );
    }
    for preflight in [
        BinaryFallbackPreflight::NotNeeded,
        preflight_binary_fallback(&trailing, GameDataEncoding::MessagePack, None),
    ] {
        let result = materialize_compact_game_data_frame(
            &trailing,
            GameDataEncoding::MessagePack,
            preflight,
            None,
        );
        assert!(
            matches!(result, Err(GameDataMaterializationError::Undeliverable(_))),
            "compact fallback must refuse trailing JSON"
        );
    }
}

fn trailing_message_payload() -> Vec<u8> {
    let mut payload = rmp_serde::to_vec_named(&serde_json::json!({"x": 1}))
        .expect("encode valid MessagePack fixture");
    payload.push(0x79);
    payload
}

const PLAYER_A_STR: &str = "00112233-4455-6677-8899-aabbccddeeff";

fn player_a() -> Uuid {
    Uuid::from_u128(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff)
}

#[test]
fn outbound_payload_limit_accepts_boundary_and_rejects_limit_plus_one_for_both_encodings() {
    let text_message = ServerMessage::Error {
        message: "four-byte UTF-8: 🐟".to_string(),
        error_code: None,
    };
    let text_size = serialize_json_text(&text_message)
        .expect("text fixture serializes")
        .len();
    let exact_text = serialize_json_text_limited(&text_message, text_size, 0, "test")
        .expect("text exact boundary is accepted");
    assert_eq!(exact_text.len(), text_size);
    assert!(matches!(
        serialize_json_text_limited(&text_message, text_size - 1, 0, "test"),
        Err(BoundedSerializationError::MessageTooLarge { size, max })
            if size > max && max == text_size - 1
    ));

    let binary_message = ServerMessage::GameDataBinary {
        from_player: player_a(),
        encoding: GameDataEncoding::MessagePack,
        payload: Bytes::from(vec![7_u8; 512]),
        seq: Some(1),
        epoch: Some(1),
        class: None,
        key: None,
        sender_index: None,
        codec: None,
    };
    let binary_size = application_payload_len(
        &materialize_game_data_frame_limited(
            &binary_message,
            RecipientWireProfile::legacy(true, GameDataEncoding::MessagePack),
            BinaryFallbackPreflight::NotNeeded,
            None,
            crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE,
        )
        .expect("binary fixture materializes")
        .frame,
    )
    .expect("binary fixture has application payload");
    let exact_binary = materialize_game_data_frame_limited(
        &binary_message,
        RecipientWireProfile::legacy(true, GameDataEncoding::MessagePack),
        BinaryFallbackPreflight::NotNeeded,
        None,
        binary_size,
    )
    .expect("binary exact boundary is accepted");
    assert_eq!(
        application_payload_len(&exact_binary.frame),
        Some(binary_size)
    );
    assert!(matches!(
        materialize_game_data_frame_limited(
            &binary_message,
            RecipientWireProfile::legacy(true, GameDataEncoding::MessagePack),
            BinaryFallbackPreflight::NotNeeded,
            None,
            binary_size - 1),
        Err(GameDataMaterializationError::MessageTooLarge { size, max })
            if size > max && max == binary_size - 1
    ));
}

// Miri skips this one like the near-limit serializers below: it asserts
// encoded-size limits over large aggregate snapshots (pure serde_json
// byte-exactness, minutes under the interpreter, no UB surface). Native
// CI runs it at full size.
#[test]
#[cfg_attr(miri, ignore)]
fn aggregate_reconnect_snapshot_and_replay_obey_the_encoded_message_limit() {
    let player = PlayerInfo {
        id: player_a(),
        name: "aggregate-player".to_string(),
        is_authority: true,
        is_ready: false,
        connected_at: Some(Timestamp::now()),
        connection_info: Some(Box::new(ConnectionInfo::WebRTC {
            sdp: Some("s".repeat(512)),
            ice_candidates: vec!["candidate".repeat(32)],
        })),
        epoch: Some(1),
        seq: Some(7),
        sender_index: None,
        region_id: "test".to_string(),
        game_data_codecs: None,
        game_data_format: None,
    };
    let replay_event = ServerMessage::PlayerJoined {
        player: player.clone(),
    };
    let aggregate = ServerMessage::Reconnected(Box::new(ReconnectedPayload {
        room_id: RoomId::from_u128(2),
        room_code: "LIMIT1".to_string(),
        player_id: player.id,
        game_name: "aggregate-limit".to_string(),
        max_players: 100,
        supports_authority: true,
        current_players: vec![player.clone(); 4],
        is_authority: true,
        lobby_state: LobbyState::Lobby,
        ready_players: Vec::new(),
        relay_type: "matchbox".to_string(),
        current_spectators: Vec::new(),
        ice_servers: Vec::new(),
        missed_events: vec![replay_event.clone(); 4],
        replay: Some(ReplayStatus::Complete),
        sender_watermarks: Vec::new(),
        reconnection_token: Some("r".repeat(64)),
    }));

    let event_size = serialize_json_text(&replay_event)
        .expect("replay event serializes")
        .len();
    let aggregate_size = serialize_json_text(&aggregate)
        .expect("aggregate reconnect serializes")
        .len();
    assert!(
            aggregate_size > event_size.saturating_mul(4),
            "fixture must exercise roster plus replay aggregation: event={event_size}, aggregate={aggregate_size}"
        );
    assert_eq!(
        serialize_json_text_limited(&aggregate, aggregate_size, 0, "aggregate")
            .expect("complete aggregate is accepted at exact boundary")
            .len(),
        aggregate_size
    );
    assert!(matches!(
        serialize_json_text_limited(&aggregate, aggregate_size - 1, 0, "aggregate"),
        Err(BoundedSerializationError::MessageTooLarge { size, max })
            if size > max && max == aggregate_size - 1
    ));
}

#[test]
fn spectator_snapshot_obeys_the_complete_encoded_message_limit() {
    let spectator = SpectatorInfo {
        id: player_a(),
        name: "spectator".repeat(8),
        connected_at: Some(Timestamp::now()),
        sender_index: None,
        game_data_codecs: None,
        game_data_format: None,
    };
    let message = ServerMessage::SpectatorJoined(Box::new(SpectatorJoinedPayload {
        room_id: RoomId::from_u128(3),
        room_code: "WATCH1".to_string(),
        spectator_id: spectator.id,
        game_name: "spectator-limit".to_string(),
        current_players: Vec::new(),
        current_spectators: vec![spectator; 16],
        lobby_state: LobbyState::Lobby,
        reason: None,
    }));
    let size = serialize_json_text(&message)
        .expect("spectator snapshot serializes")
        .len();

    assert_eq!(
        serialize_json_text_limited(&message, size, 0, "spectator")
            .expect("snapshot exact boundary is accepted")
            .len(),
        size
    );
    assert!(matches!(
        serialize_json_text_limited(&message, size - 1, 0, "spectator"),
        Err(BoundedSerializationError::MessageTooLarge { size: attempted, max })
            if attempted > max && max == size - 1
    ));
}

/// Issue #525: a fan-out constructor that forgot `spectator_count`
/// fails open — the event keeps the parseable full-roster shape instead
/// of being slimmed to a countless delta.
#[test]
fn spectator_fan_out_without_a_count_fails_open_to_the_full_roster() {
    let spectator = SpectatorInfo {
        id: player_a(),
        name: "Watcher".to_string(),
        connected_at: Some(Timestamp::now()),
        sender_index: None,
        game_data_codecs: None,
        game_data_format: None,
    };
    let countless = ServerMessage::NewSpectatorJoined {
        spectator: spectator.clone(),
        current_spectators: vec![spectator.clone()],
        spectator_count: None,
        reason: None,
    };
    let mut event = countless;
    slim_spectator_fan_out_for_v3(&mut event);
    assert!(matches!(
        &event,
        ServerMessage::NewSpectatorJoined {
            current_spectators,
            spectator_count: None,
            ..
        } if current_spectators.len() == 1
    ));

    let mut counted = ServerMessage::SpectatorDisconnected {
        spectator_id: spectator.id,
        reason: None,
        current_spectators: vec![spectator],
        spectator_count: Some(1),
    };
    slim_spectator_fan_out_for_v3(&mut counted);
    assert!(matches!(
        &counted,
        ServerMessage::SpectatorDisconnected {
            current_spectators,
            spectator_count: Some(1),
            ..
        } if current_spectators.is_empty()
    ));
}

/// Issues #529/#539: a correlated `SpectatorLeft` result nests the same
/// remaining-spectator roster the top-level fan-out carries, so the v3
/// projection must cover the correlated form too (production path: the
/// leaving spectator's acknowledgement).
#[test]
fn correlated_spectator_left_projection_trims_the_v2_only_roster() {
    let rosters = |connected_at: Option<jiff::Timestamp>| {
        vec![
            SpectatorInfo {
                id: player_a(),
                name: "Keeper".to_string(),
                connected_at,
                sender_index: None,
                game_data_codecs: None,
                game_data_format: None,
            },
            SpectatorInfo {
                id: Uuid::from_u128(2),
                name: "Watcher".to_string(),
                connected_at,
                sender_index: None,
                game_data_codecs: None,
                game_data_format: None,
            },
        ]
    };
    let seeded = RoomOperationResult::SpectatorLeft {
        room_id: None,
        room_code: None,
        reason: None,
        current_spectators: rosters(Some(Timestamp::now())),
    };
    assert!(room_operation_result_needs_v3_projection(&seeded));
    let mut projected = seeded;
    project_room_operation_result_for_v3(&mut projected);
    match projected {
        RoomOperationResult::SpectatorLeft {
            current_spectators, ..
        } => {
            assert!(
                current_spectators
                    .iter()
                    .all(|spectator| spectator.connected_at.is_none()),
                "the correlated projection must strip every roster join time"
            );
            assert_eq!(current_spectators.len(), 2, "the roster itself survives");
        }
        other => panic!("variant drifted: {other:?}"),
    }

    let clean = RoomOperationResult::SpectatorLeft {
        room_id: None,
        room_code: None,
        reason: None,
        current_spectators: rosters(None),
    };
    assert!(!room_operation_result_needs_v3_projection(&clean));
}

/// Issue #274: only an unresolved socket write fences the queue behind it.
///
/// The fence stops a closing connection from writing past a payload whose
/// wire position is unknown. It must therefore fire for exactly one
/// terminal state — the write future dropped before resolving — because a
/// false positive would make every healthy teardown abandon its queue.
#[tokio::test]
async fn only_an_unresolved_socket_write_fences_the_queue_behind_it() {
    use crate::coordination::outbound_queue::{channel, DataDeliveryMetadata};
    use crate::database::DatabaseConfig;
    use crate::protocol::RoomId;
    use crate::server::ServerConfig;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Resolution {
        Written,
        UnsupportedFormat,
        RejectedBeforeWrite,
        AbandonedInFlight,
    }

    for (resolution, expected_fence) in [
        (Resolution::Written, false),
        (Resolution::UnsupportedFormat, false),
        (Resolution::RejectedBeforeWrite, false),
        (Resolution::AbandonedInFlight, true),
    ] {
        let server = EnhancedGameServer::new(
            ServerConfig::default(),
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await
        .expect("construct accounting-fence test server");
        let (_tx, rx) = channel(4, 4);
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        let from_player = PlayerId::from_u128(3);
        let metadata = DataDeliveryMetadata {
            class: crate::protocol::DeliveryClass::Reliable,
            key: None,
            from_player,
            room_id: RoomId::from_u128(5),
            epoch: 1,
            seq: 7,
        };

        {
            let mut accounting = SendAccounting::new(
                &rx,
                &server,
                &probe_state,
                from_player,
                Some(crate::protocol::DeliveryClass::Reliable),
            );
            match resolution {
                Resolution::Written => accounting.complete_written(),
                Resolution::UnsupportedFormat => {
                    let _coalesced = accounting.complete_unsupported(Some(metadata));
                }
                Resolution::RejectedBeforeWrite => {
                    accounting.complete_rejected_before_write();
                    accounting.complete_rejected_before_write();
                }
                Resolution::AbandonedInFlight => {}
            }
        }

        assert_eq!(
            rx.abandoned_in_flight_write(),
            expected_fence,
            "{resolution:?}: the teardown fence must reflect exactly this terminal state"
        );
        assert_eq!(
            server
                .metrics()
                .websocket_messages_dropped
                .load(Ordering::Relaxed),
            u64::from(!matches!(resolution, Resolution::Written)),
            "{resolution:?}: terminal accounting must be idempotent"
        );
    }
}

async fn accounting_test_server() -> Arc<EnhancedGameServer> {
    EnhancedGameServer::new(
        crate::server::ServerConfig::default(),
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        crate::database::DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("construct batch-accounting test server")
}

/// What one accounting outcome left behind: the teardown fence, the
/// per-class delivery metrics, the dropped-message count, and the
/// connection's `dropped_for_you` count.
fn accounting_outcome(
    rx: &OutboundReceiver,
    server: &EnhancedGameServer,
    player_id: PlayerId,
) -> (
    bool,
    crate::metrics::DeliveryMetricsByClass,
    u64,
    Option<u64>,
) {
    let metrics = server.metrics();
    (
        rx.abandoned_in_flight_write(),
        metrics.delivery_metrics_by_class(),
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        metrics
            .connection_delivery_stats(&player_id)
            .map(|stats| stats.dropped_for_you.load(Ordering::Relaxed)),
    )
}

/// A server whose metrics track `player_id`'s connection, and a queue
/// that reports into the same metrics.
async fn tracked_accounting_queue(
    player_id: PlayerId,
) -> (
    Arc<EnhancedGameServer>,
    crate::coordination::outbound_queue::OutboundSender,
    OutboundReceiver,
) {
    let server = accounting_test_server().await;
    let _stats = server
        .metrics()
        .register_connection_delivery_stats(player_id);
    let (tx, rx) =
        crate::coordination::outbound_queue::channel_with_metrics(1, 1, server.metrics());
    (server, tx, rx)
}

/// An unresolved one-item batch leaves exactly what an unresolved
/// `SendAccounting` leaves, for every class and for control.
#[tokio::test]
async fn one_item_batch_drop_matches_the_single_write_drop() {
    use crate::protocol::DeliveryClass;

    for class in [
        Some(DeliveryClass::Reliable),
        Some(DeliveryClass::Latest),
        Some(DeliveryClass::Volatile),
        None,
    ] {
        let player_id = PlayerId::from_u128(1);
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

        let (single_server, _single_tx, single_rx) = tracked_accounting_queue(player_id).await;
        drop(SendAccounting::new(
            &single_rx,
            &single_server,
            &probe_state,
            player_id,
            class,
        ));

        let (batch_server, _batch_tx, batch_rx) = tracked_accounting_queue(player_id).await;
        let mut batch = BatchAccounting::new(&batch_rx, &batch_server, player_id);
        assert!(batch.push(class, 64));
        drop(batch);

        let single = accounting_outcome(&single_rx, &single_server, player_id);
        assert!(single.0, "{class:?}: the single write must fence");
        assert_eq!(
            single.3,
            Some(1),
            "{class:?}: the single write counts one drop for the connection"
        );
        assert_eq!(
            accounting_outcome(&batch_rx, &batch_server, player_id),
            single,
            "{class:?}: a one-item batch must drop like a single write"
        );
    }
}

/// A dropped batch fences the queue once and counts every item it owned
/// as abandoned. An empty batch owns nothing and leaves no trace.
#[tokio::test]
async fn dropped_batch_abandons_every_item_it_owned() {
    use crate::protocol::DeliveryClass;

    let player_id = PlayerId::from_u128(1);
    let (server, _tx, rx) = tracked_accounting_queue(player_id).await;
    drop(BatchAccounting::new(&rx, &server, player_id));
    let (fenced, by_class, dropped, dropped_for_you) = accounting_outcome(&rx, &server, player_id);
    assert!(!fenced, "an empty batch must not fence");
    assert_eq!(
        (by_class, dropped, dropped_for_you),
        (
            crate::metrics::DeliveryMetricsByClass::default(),
            0,
            Some(0)
        )
    );

    let mut batch = BatchAccounting::new(&rx, &server, player_id);
    for class in [
        DeliveryClass::Reliable,
        DeliveryClass::Volatile,
        DeliveryClass::Reliable,
    ] {
        assert!(batch.push(Some(class), 64));
    }
    drop(batch);
    let (fenced, by_class, dropped, dropped_for_you) = accounting_outcome(&rx, &server, player_id);
    assert!(fenced, "a dropped batch must fence the queue behind it");
    assert_eq!(
        (
            by_class.reliable.abandoned,
            by_class.latest.abandoned,
            by_class.volatile.abandoned
        ),
        (2, 0, 1)
    );
    assert_eq!(
        (dropped, dropped_for_you),
        (3, Some(3)),
        "each abandoned item counts as one drop for the server and the connection"
    );
}

/// A written batch counts each classed item as delivered, returns its
/// payload bytes for the egress charge, and does not fence or abandon
/// anything on drop. A class-less item counts nothing, as in
/// `SendAccounting`. After it resolves, the batch owns only new items.
#[tokio::test]
async fn written_batch_counts_each_item_and_does_not_fence() {
    use crate::protocol::DeliveryClass;

    let player_id = PlayerId::from_u128(1);
    let (server, _tx, rx) = tracked_accounting_queue(player_id).await;
    let mut batch = BatchAccounting::new(&rx, &server, player_id);
    for (class, payload_len) in [
        (Some(DeliveryClass::Reliable), 100),
        (Some(DeliveryClass::Latest), 20),
        (None, 7),
        (Some(DeliveryClass::Reliable), 3),
    ] {
        assert!(batch.push(class, payload_len));
    }
    assert_eq!(batch.len(), 4);
    assert_eq!(batch.payload_bytes(), 130);
    assert_eq!(batch.complete_written(), 130);
    assert_eq!((batch.len(), batch.payload_bytes()), (0, 0));

    // Reuse: only the new item is owned, then written.
    assert!(batch.push(Some(DeliveryClass::Volatile), 5));
    assert_eq!(batch.payload_bytes(), 5);
    assert_eq!(batch.complete_written(), 5);
    drop(batch);

    let (fenced, by_class, dropped, dropped_for_you) = accounting_outcome(&rx, &server, player_id);
    assert!(!fenced, "a written batch must not fence");
    assert_eq!(
        (
            by_class.reliable.delivered,
            by_class.latest.delivered,
            by_class.volatile.delivered
        ),
        (2, 1, 1)
    );
    assert_eq!(
        (
            by_class.reliable.abandoned,
            by_class.latest.abandoned,
            by_class.volatile.abandoned,
            dropped,
            dropped_for_you
        ),
        (0, 0, 0, 0, Some(0))
    );
}

/// A full batch has no room and takes no more items, so the writer
/// flushes before it pops another one.
#[tokio::test]
async fn full_batch_refuses_another_item() {
    use crate::protocol::DeliveryClass;

    let player_id = PlayerId::from_u128(1);
    let (server, _tx, rx) = tracked_accounting_queue(player_id).await;
    let mut batch = BatchAccounting::new(&rx, &server, player_id);
    for _ in 0..MAX_COALESCED_FRAMES {
        assert!(batch.has_room());
        assert!(batch.push(Some(DeliveryClass::Reliable), 1));
    }
    assert!(!batch.has_room());
    assert!(!batch.push(Some(DeliveryClass::Volatile), 1));
    assert_eq!(batch.len(), MAX_COALESCED_FRAMES);
    assert_eq!(batch.complete_written(), MAX_COALESCED_FRAMES);
    assert!(batch.has_room(), "a resolved batch has room again");
    let (_, by_class, _, _) = accounting_outcome(&rx, &server, player_id);
    assert_eq!(
        by_class.reliable.delivered,
        u64::try_from(MAX_COALESCED_FRAMES).unwrap_or(u64::MAX)
    );
    assert_eq!(
        by_class.volatile.delivered, 0,
        "the refused item is not owned"
    );
}

/// An omission whose exact range did not fit the pending report is only
/// safe once that range is held. Until then the recipient has a hole that
/// nothing describes: the counter is clamped to the written frontier, so a
/// teardown that flushed the rest of the queue would show a sequence
/// skipping an omission it was never told about.
#[tokio::test]
async fn an_unheld_undeliverable_range_fences_the_queue() {
    use crate::coordination::outbound_queue::{channel, DataDeliveryMetadata};
    use crate::database::DatabaseConfig;
    use crate::protocol::{RoomId, DELIVERY_REPORT_MAX_GAPS};
    use crate::server::ServerConfig;

    let server = EnhancedGameServer::new(
        ServerConfig::default(),
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("construct unheld-range test server");
    let (tx, rx) = channel(4, 4);
    tx.set_protocol_version(3);
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
    let room_id = RoomId::from_u128(5);
    let metadata = |sender: u128| DataDeliveryMetadata {
        class: crate::protocol::DeliveryClass::Reliable,
        key: None,
        from_player: PlayerId::from_u128(sender),
        room_id,
        epoch: 1,
        seq: 7,
    };

    // Fill the pending report so the next omission cannot coalesce: each
    // range comes from a different sender, so none of them merge.
    for sender in 0..DELIVERY_REPORT_MAX_GAPS as u128 {
        assert!(
            rx.record_unsupported_format(metadata(sender)),
            "range {sender} should fit the pending report"
        );
    }
    let overflow = metadata(DELIVERY_REPORT_MAX_GAPS as u128);

    {
        let mut accounting = SendAccounting::new(
            &rx,
            &server,
            &probe_state,
            overflow.from_player,
            Some(crate::protocol::DeliveryClass::Reliable),
        );
        assert!(
            !accounting.complete_unsupported(Some(overflow)),
            "the overflow range must require the pending report to be written first"
        );
        // The write that would make room is cancelled here: the send task's
        // close `select!` can drop it at any await, so `hold_unsupported`
        // never runs.
    }

    assert!(
        rx.abandoned_in_flight_write(),
        "an omission whose range was never held must fence the remaining queue"
    );
}

#[test]
fn unsupported_binary_fallback_preflight_is_exact() {
    let message = |encoding, payload: &'static [u8]| ServerMessage::GameDataBinary {
        from_player: player_a(),
        encoding,
        payload: bytes::Bytes::from_static(payload),
        seq: Some(1),
        epoch: Some(1),
        class: None,
        key: None,
        sender_index: None,
        codec: None,
    };

    assert!(preflight_binary_fallback(
        &message(GameDataEncoding::MessagePack, &[0xc1]),
        GameDataEncoding::Json,
        None,
    )
    .is_unsupported());
    assert!(preflight_binary_fallback(
        &message(GameDataEncoding::Rkyv, &[0x01]),
        GameDataEncoding::Json,
        None,
    )
    .is_unsupported());
    // Issue #627: protobuf is opaque to the server like rkyv — no JSON
    // fallback, only an `unsupported_format` delivery report.
    assert!(preflight_binary_fallback(
        &message(GameDataEncoding::Protobuf, &[0x01]),
        GameDataEncoding::Json,
        None,
    )
    .is_unsupported());
    // Every directed pair from an opaque source is unsupported: the
    // MessagePack target takes the same refusal as the JSON target.
    assert!(preflight_binary_fallback(
        &message(GameDataEncoding::Rkyv, &[0x01]),
        GameDataEncoding::MessagePack,
        None,
    )
    .is_unsupported());
    assert!(preflight_binary_fallback(
        &message(GameDataEncoding::Protobuf, &[0x01]),
        GameDataEncoding::MessagePack,
        None,
    )
    .is_unsupported());
    assert!(!preflight_binary_fallback(
        &message(GameDataEncoding::MessagePack, &[0xc1]),
        GameDataEncoding::MessagePack,
        None,
    )
    .is_unsupported());
    assert!(!preflight_binary_fallback(
        &message(GameDataEncoding::MessagePack, &[0x01]),
        GameDataEncoding::Json,
        None,
    )
    .is_unsupported());
}

#[test]
fn binary_fallback_decode_budget_rejects_compact_tree_before_cache_allocation() {
    let payload =
        rmp_serde::to_vec(&vec![None::<u8>; 4_096]).expect("encode compact MessagePack array");
    assert!(
        payload.len() > 64,
        "fixture must exceed the tiny decode budget"
    );
    let message = ServerMessage::GameDataBinary {
        from_player: player_a(),
        encoding: GameDataEncoding::MessagePack,
        payload: Bytes::from(payload),
        seq: Some(1),
        epoch: Some(1),
        class: None,
        key: None,
        sender_index: None,
        codec: None,
    };
    let cache = RelayFrameCache::for_message(&message).expect("binary message has cache");

    let preflight =
        preflight_binary_fallback_limited(&message, GameDataEncoding::Json, Some(&cache), 64);
    assert!(preflight.is_unsupported());
    assert!(
        cache.decoded_fallback.get().is_none(),
        "over-budget compact input must be rejected before allocating and retaining a Value tree"
    );
}

/// `project_outbound_frame` alone decides what a queued message becomes on
/// one recipient's wire. Each row pins one outcome the writer acts on.
#[test]
fn outbound_projection_decides_frame_drop_or_report_per_recipient() {
    #[derive(Debug)]
    enum Expected {
        Frame(Message),
        DropBeforeWrite,
        Undeliverable(GameDataEncoding),
        TooLarge,
        Materialization,
    }
    let recipient = Uuid::from_u128(0xfeed);
    let data = serde_json::json!({"x": 1.5, "y": -2.0});
    let game_data = ServerMessage::GameData {
        from_player: player_a(),
        data: data.clone(),
        seq: Some(7),
        epoch: Some(2),
        class: Some(crate::protocol::DeliveryClass::Reliable),
        key: None,
        sender_index: None,
    };
    let unstamped_game_data = ServerMessage::GameData {
        from_player: player_a(),
        data,
        seq: None,
        epoch: None,
        class: None,
        key: None,
        sender_index: None,
    };
    let going_away = ServerMessage::GoingAway {
        deadline_ms: 1,
        retry_after_secs: None,
    };
    let rkyv = ServerMessage::GameDataBinary {
        from_player: player_a(),
        encoding: GameDataEncoding::Rkyv,
        payload: bytes::Bytes::from_static(&[0x01]),
        seq: Some(1),
        epoch: Some(1),
        class: None,
        key: None,
        sender_index: None,
        codec: None,
    };
    let addressed_elsewhere = ServerMessage::AddressedGameDataBinary {
        from_player: player_a(),
        recipient: player_a(),
        room_id: Uuid::from_u128(1),
        encoding: GameDataEncoding::MessagePack,
        payload: bytes::Bytes::from_static(&[0x01]),
        receipt: 1,
        epoch: 1,
        sender_index: 0,
        codec: None,
    };
    let long_error = ServerMessage::Error {
        message: "x".repeat(64),
        error_code: None,
    };
    let frame = |message: &ServerMessage| {
        Expected::Frame(serialize_json_frame(message).expect("expected frame"))
    };
    let json = GameDataEncoding::Json;
    let cases = [
        (
            "v3 game data",
            &game_data,
            true,
            json,
            1024,
            frame(&game_data),
        ),
        (
            "v2 game data",
            &game_data,
            false,
            json,
            1024,
            frame(&unstamped_game_data),
        ),
        (
            "v3-only on v3",
            &going_away,
            true,
            json,
            1024,
            frame(&going_away),
        ),
        (
            "v3-only on v2",
            &going_away,
            false,
            json,
            1024,
            Expected::DropBeforeWrite,
        ),
        (
            "rkyv to JSON",
            &rkyv,
            true,
            json,
            1024,
            Expected::Undeliverable(GameDataEncoding::Rkyv),
        ),
        (
            "addressed to another player",
            &addressed_elsewhere,
            true,
            GameDataEncoding::MessagePack,
            1024,
            Expected::Materialization,
        ),
        (
            "over the limit",
            &long_error,
            true,
            json,
            16,
            Expected::TooLarge,
        ),
    ];
    for (name, message, supports_v3, format, max, expected) in cases {
        let preflight = preflight_binary_fallback_limited(message, format, None, max);
        let projected = project_outbound_frame(
            message,
            None,
            &recipient,
            RecipientWireProfile::legacy(supports_v3, format),
            preflight,
            max,
        );
        match (projected, expected) {
            (Ok(OutboundProjection::Frame(actual)), Expected::Frame(expected)) => {
                assert_eq!(actual, expected, "{name}");
            }
            (Ok(OutboundProjection::DropBeforeWrite), Expected::DropBeforeWrite)
            | (Err(SendMessageError::MessageTooLarge { .. }), Expected::TooLarge)
            | (Err(SendMessageError::Materialization), Expected::Materialization) => {}
            (
                Ok(OutboundProjection::Undeliverable {
                    from_player,
                    encoding,
                    reason,
                }),
                Expected::Undeliverable(expected),
            ) => {
                assert_eq!(from_player, player_a(), "{name}");
                assert_eq!(encoding, expected, "{name}");
                assert!(!reason.is_empty(), "{name}");
            }
            (actual, expected) => panic!("{name}: got {actual:?}, expected {expected:?}"),
        }
    }
}

#[test]
fn materializer_projects_exact_recipient_cohorts_and_codec_work() {
    let data = serde_json::json!({"move": "up", "n": 3});
    let text = ServerMessage::GameData {
        from_player: player_a(),
        data: data.clone(),
        seq: Some(42),
        epoch: Some(3),
        class: Some(crate::protocol::DeliveryClass::Reliable),
        key: None,
        sender_index: None,
    };

    for text in text_carriers(&text) {
        let v2_text = materialize_game_data_frame(
            &text,
            false,
            GameDataEncoding::Json,
            BinaryFallbackPreflight::NotNeeded,
            None,
        )
        .expect("v2 text projection");
        assert_eq!(
            v2_text.frame,
            serialize_json_frame(&ServerMessage::GameData {
                from_player: player_a(),
                data: data.clone(),
                seq: None,
                epoch: None,
                class: None,
                key: None,
                sender_index: None,
            })
            .expect("expected v2 text")
        );
        assert_eq!(
            v2_text.work,
            SerializationWork {
                json_encodes: text_frame_json_encodes(&text),
                ..SerializationWork::default()
            }
        );

        let v3_text = materialize_game_data_frame(
            &text,
            true,
            GameDataEncoding::Json,
            BinaryFallbackPreflight::NotNeeded,
            None,
        )
        .expect("v3 text projection");
        assert_eq!(
            v3_text.frame,
            serialize_json_frame(&text).expect("expected v3 text")
        );
        assert_eq!(
            v3_text.work,
            SerializationWork {
                json_encodes: text_frame_json_encodes(&text),
                ..SerializationWork::default()
            }
        );
    }

    let payload: Bytes = rmp_serde::to_vec_named(&data)
        .expect("MessagePack fixture")
        .into();
    let binary = ServerMessage::GameDataBinary {
        from_player: player_a(),
        encoding: GameDataEncoding::MessagePack,
        payload: payload.clone(),
        seq: Some(42),
        epoch: Some(3),
        class: None,
        key: None,
        sender_index: None,
        codec: None,
    };
    for supports_v3 in [false, true] {
        let direct = materialize_game_data_frame(
            &binary,
            supports_v3,
            GameDataEncoding::MessagePack,
            BinaryFallbackPreflight::NotNeeded,
            None,
        )
        .expect("direct MessagePack projection");
        let stamp = supports_v3.then_some((42, 3));
        assert_eq!(
            direct.frame,
            Message::Binary(
                encode_binary_game_data(
                    player_a(),
                    GameDataEncoding::MessagePack,
                    &payload,
                    stamp.map(|value| value.0),
                    stamp.map(|value| value.1),
                )
                .expect("expected direct binary")
            )
        );
        assert_eq!(
            direct.work,
            SerializationWork {
                message_pack_encodes: 1,
                ..SerializationWork::default()
            }
        );

        let fallback = materialize_game_data_frame(
            &binary,
            supports_v3,
            GameDataEncoding::Json,
            preflight_binary_fallback(&binary, GameDataEncoding::Json, None),
            None,
        )
        .expect("MessagePack-to-JSON fallback");
        let expected = ServerMessage::GameData {
            from_player: player_a(),
            data: data.clone(),
            seq: stamp.map(|value| value.0),
            epoch: stamp.map(|value| value.1),
            class: None,
            key: None,
            sender_index: None,
        };
        assert_eq!(
            fallback.frame,
            serialize_json_frame(&expected).expect("expected fallback text")
        );
        assert_eq!(
            fallback.work,
            SerializationWork {
                json_encodes: 1,
                message_pack_decodes: 1,
                ..SerializationWork::default()
            }
        );
    }

    assert!(matches!(
        materialize_game_data_frame(
            &ServerMessage::GameDataBinary {
                from_player: player_a(),
                encoding: GameDataEncoding::MessagePack,
                payload,
                seq: Some(42),
                epoch: None,
                class: None,
                key: None,
                sender_index: None,
                codec: None,
            },
            true,
            GameDataEncoding::MessagePack,
            BinaryFallbackPreflight::NotNeeded,
            None,
        ),
        Err(GameDataMaterializationError::InvalidV3Stamp)
    ));
}

/// A protocol-v3 recipient must never receive an incomplete or zero
/// `(seq, epoch)` relay stamp on EITHER carrier. The binary path fails
/// closed; the text path must too — a silently unsequenced text frame
/// would break the recipient-side gap-accountability contract without any
/// signal, and a zero stamp would break the non-zero stamp contract the
/// binary carrier already enforces.
#[test]
fn text_delivery_stamp_must_be_complete_and_nonzero_for_v3_recipients() {
    let data = serde_json::json!({ "tick": 7 });
    for (seq, epoch) in [
        (Some(1u64), None),
        (None, Some(1u32)),
        (None, None),
        (Some(0u64), Some(1u32)),
        (Some(1u64), Some(0u32)),
        (Some(0u64), Some(0u32)),
    ] {
        let message = ServerMessage::GameData {
            from_player: player_a(),
            data: data.clone(),
            seq,
            epoch,
            class: None,
            key: None,
            sender_index: None,
        };
        for message in text_carriers(&message) {
            assert!(
                matches!(
                    materialize_game_data_frame(
                        &message,
                        true,
                        GameDataEncoding::Json,
                        BinaryFallbackPreflight::NotNeeded,
                        None,
                    ),
                    Err(GameDataMaterializationError::InvalidV3Stamp)
                ),
                "invalid stamp {seq:?}/{epoch:?} must fail closed for a v3 text recipient"
            );
            // A pre-v3 recipient of the same frame is unaffected: the metadata
            // is stripped and delivery proceeds.
            materialize_game_data_frame(
                &message,
                false,
                GameDataEncoding::Json,
                BinaryFallbackPreflight::NotNeeded,
                None,
            )
            .expect("v2 text projection strips the incomplete stamp");
        }
    }
}

/// The `GameDataBinary` stamp gate must fire before the carrier split: a
/// format-mismatched v3 recipient takes the text fallback projection,
/// which would otherwise carry the zero stamps the binary carrier
/// rejects. Both sides of the split share one fail-closed contract.
#[test]
fn binary_fallback_text_projection_rejects_zero_v3_stamps() {
    let payload = Bytes::from_static(b"opaque");
    for (seq, epoch) in [
        (Some(0u64), Some(1u32)),
        (Some(1u64), Some(0u32)),
        (Some(0u64), Some(0u32)),
    ] {
        let message = ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: payload.clone(),
            seq,
            epoch,
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        assert!(
            matches!(
                materialize_game_data_frame(
                    &message,
                    true,
                    GameDataEncoding::Json,
                    BinaryFallbackPreflight::NotNeeded,
                    None,
                ),
                Err(GameDataMaterializationError::InvalidV3Stamp)
            ),
            "zero stamp {seq:?}/{epoch:?} must fail closed on the binary-fallback text projection"
        );
    }
}

#[test]
fn relay_cache_reuses_wire_cohorts_and_decodes_message_pack_once() {
    let data = serde_json::json!({"move": "up", "n": 3});
    let text = ServerMessage::GameData {
        from_player: player_a(),
        data: data.clone(),
        seq: Some(42),
        epoch: Some(3),
        class: Some(crate::protocol::DeliveryClass::Reliable),
        key: None,
        sender_index: None,
    };
    for text in text_carriers(&text) {
        let text_cache = RelayFrameCache::for_message(&text).expect("text relay cache");
        assert!(text_cache.supports(RelayFrameCohort::TextV2));
        assert!(text_cache.supports(RelayFrameCohort::TextV3));
        assert!(!text_cache.supports(RelayFrameCohort::BinaryDirectV3));
        for (index, supports_v3) in [false, true].into_iter().enumerate() {
            let first = materialize_game_data_frame(
                &text,
                supports_v3,
                GameDataEncoding::Json,
                BinaryFallbackPreflight::NotNeeded,
                Some(&text_cache),
            )
            .expect("first text cohort projection");
            let reused = materialize_game_data_frame(
                &text,
                supports_v3,
                GameDataEncoding::Json,
                BinaryFallbackPreflight::NotNeeded,
                Some(&text_cache),
            )
            .expect("reused text cohort projection");
            assert_eq!(reused.frame, first.frame);
            // The first-initializing cohort performs the relay's one full
            // `data` serialization; its sibling cohort derives the shared
            // body instead of re-encoding the tree.
            assert_eq!(
                first.work.json_encodes,
                u64::from(index == 0) * text_frame_json_encodes(&text)
            );
            assert_eq!(reused.work, SerializationWork::default());
        }
    }

    let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
    let binary = ServerMessage::GameDataBinary {
        from_player: player_a(),
        encoding: GameDataEncoding::MessagePack,
        payload: payload.into(),
        seq: Some(42),
        epoch: Some(3),
        class: None,
        key: None,
        sender_index: None,
        codec: None,
    };
    let binary_cache = RelayFrameCache::for_message(&binary).expect("binary relay cache");
    assert!(binary_cache.supports(RelayFrameCohort::BinaryDirectV2));
    assert!(binary_cache.supports(RelayFrameCohort::BinaryFallbackV3));
    assert!(!binary_cache.supports(RelayFrameCohort::TextV3));
    assert!(RelayFrameCache::for_message(&ServerMessage::RoomLeft).is_none());
    for (index, supports_v3) in [false, true].into_iter().enumerate() {
        let preflight =
            preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&binary_cache));
        let first = materialize_game_data_frame(
            &binary,
            supports_v3,
            GameDataEncoding::Json,
            preflight,
            Some(&binary_cache),
        )
        .expect("first fallback cohort projection");
        // Index 0 initializes first: one full serialization plus the
        // relay's one shared MessagePack decode. Index 1 derives the
        // shared body and performs no codec work.
        assert_eq!(first.work.json_encodes, u64::from(index == 0));
        assert_eq!(first.work.message_pack_decodes, u64::from(index == 0));

        let preflight =
            preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&binary_cache));
        let reused = materialize_game_data_frame(
            &binary,
            supports_v3,
            GameDataEncoding::Json,
            preflight,
            Some(&binary_cache),
        )
        .expect("reused fallback cohort projection");
        assert_eq!(reused.frame, first.frame);
        assert_eq!(reused.work, SerializationWork::default());
    }

    for supports_v3 in [false, true] {
        let first = materialize_game_data_frame(
            &binary,
            supports_v3,
            GameDataEncoding::MessagePack,
            BinaryFallbackPreflight::NotNeeded,
            Some(&binary_cache),
        )
        .expect("first direct binary cohort projection");
        let reused = materialize_game_data_frame(
            &binary,
            supports_v3,
            GameDataEncoding::MessagePack,
            BinaryFallbackPreflight::NotNeeded,
            Some(&binary_cache),
        )
        .expect("reused direct binary cohort projection");
        assert_eq!(reused.frame, first.frame);
        assert_eq!(first.work.message_pack_encodes, 1);
        assert_eq!(reused.work, SerializationWork::default());
    }
}

fn compact_wire(frame: &MaterializedFrame) -> Vec<u8> {
    match &frame.frame {
        Message::Binary(bytes) => bytes.to_vec(),
        other => panic!("a compact frame is binary, got {other:?}"),
    }
}

fn compact_text_message(sender_index: Option<u32>) -> ServerMessage {
    ServerMessage::GameDataRaw {
        from_player: player_a(),
        data: serde_json::value::RawValue::from_string(r#"{"x":1}"#.to_string())
            .expect("raw fixture"),
        seq: Some(43),
        epoch: Some(2),
        class: None,
        key: None,
        sender_index,
    }
}

fn compact_binary_message(
    encoding: GameDataEncoding,
    payload: Vec<u8>,
    class: Option<crate::protocol::DeliveryClass>,
    key: Option<u32>,
) -> ServerMessage {
    ServerMessage::GameDataBinary {
        from_player: player_a(),
        encoding,
        payload: payload.into(),
        seq: Some(300),
        epoch: Some(2),
        class,
        key,
        sender_index: Some(130),
        codec: None,
    }
}

/// #2049: a compact recipient gets the frame layout that
/// `tests/v3_compact_wire_golden.rs` pins, for each source carrier.
#[test]
fn compact_recipient_gets_golden_frames_for_every_source() {
    let text = compact_text_message(Some(3));
    let frame = materialize_compact_game_data_frame(
        &text,
        GameDataEncoding::Json,
        BinaryFallbackPreflight::NotNeeded,
        None,
    )
    .expect("compact text frame");
    assert_eq!(
        compact_wire(&frame),
        [0x00, 0x03, 0x2b, b'{', b'"', b'x', b'"', b':', b'1', b'}']
    );

    let direct = compact_binary_message(
        GameDataEncoding::MessagePack,
        vec![0x81, 0xa1, 0x78, 0x01],
        Some(crate::protocol::DeliveryClass::Latest),
        Some(7),
    );
    let frame = materialize_compact_game_data_frame(
        &direct,
        GameDataEncoding::MessagePack,
        BinaryFallbackPreflight::NotNeeded,
        None,
    )
    .expect("compact direct frame");
    assert_eq!(
        compact_wire(&frame),
        [0x05, 0x82, 0x01, 0xac, 0x02, 0x07, 0x81, 0xa1, 0x78, 0x01]
    );

    // A MessagePack payload for a JSON-format compact recipient is
    // decoded to JSON and keeps its class and key.
    let frame = materialize_compact_game_data_frame(
        &direct,
        GameDataEncoding::Json,
        preflight_binary_fallback(&direct, GameDataEncoding::Json, None),
        None,
    )
    .expect("compact fallback frame");
    assert_eq!(
        compact_wire(&frame),
        [0x01, 0x82, 0x01, 0xac, 0x02, 0x07, b'{', b'"', b'x', b'"', b':', b'1', b'}']
    );

    // rkyv cannot be decoded without its schema: no frame.
    let opaque = compact_binary_message(GameDataEncoding::Rkyv, vec![1, 2], None, None);
    assert!(matches!(
        materialize_compact_game_data_frame(
            &opaque,
            GameDataEncoding::MessagePack,
            preflight_binary_fallback(&opaque, GameDataEncoding::MessagePack, None),
            None,
        ),
        Err(GameDataMaterializationError::Undeliverable(_))
    ));

    // A message without a sender index or stamp fails closed.
    let mut unseq = compact_text_message(Some(3));
    if let ServerMessage::GameDataRaw { seq, .. } = &mut unseq {
        *seq = None;
    }
    for unstamped in [compact_text_message(None), unseq] {
        assert!(materialize_compact_game_data_frame(
            &unstamped,
            GameDataEncoding::Json,
            BinaryFallbackPreflight::NotNeeded,
            None,
        )
        .is_err());
    }
}

/// #2049: one relay message is encoded once for each compact cohort,
/// however many compact recipients share it.
/// The JSON payload of a compact frame is serialized within what the
/// frame cap leaves after the compact envelope, as the legacy fallback
/// is: an oversized payload stops at the cap, and an exact fit is valid.
#[test]
fn compact_json_payload_stops_at_the_frame_cap() {
    let carriers = |data: &serde_json::Value| {
        let payload = rmp_serde::to_vec(data).expect("MessagePack fixture");
        [
            (
                ServerMessage::GameData {
                    from_player: player_a(),
                    data: data.clone(),
                    seq: Some(1),
                    epoch: Some(1),
                    class: None,
                    key: None,
                    sender_index: Some(0),
                },
                RelayFrameCohort::CompactText,
            ),
            (
                ServerMessage::GameDataBinary {
                    from_player: player_a(),
                    encoding: GameDataEncoding::MessagePack,
                    payload: payload.into(),
                    seq: Some(1),
                    epoch: Some(1),
                    class: None,
                    key: None,
                    sender_index: Some(0),
                    codec: None,
                },
                RelayFrameCohort::CompactBinaryFallback,
            ),
        ]
    };
    // 20,000 nulls: a 20,003-byte MessagePack array, 100,001 JSON bytes.
    let max = 65_536;
    let nulls = serde_json::Value::Array(vec![serde_json::Value::Null; 20_000]);
    for (message, cohort) in carriers(&nulls) {
        match materialize_compact_frame(&message, cohort, BinaryFallbackPreflight::NotNeeded, max) {
            Err(GameDataMaterializationError::MessageTooLarge { size, max: limit }) => {
                assert_eq!(limit, max);
                assert!(
                    size > max && size <= max + 8,
                    "{cohort:?}: serialization must stop at the cap, reported {size}"
                );
            }
            other => panic!("{cohort:?}: expected MessageTooLarge, got {other:?}"),
        }
    }

    let small = serde_json::json!({"k": "v"});
    let exact = r#"{"k":"v"}"#.len() + 3;
    for (message, cohort) in carriers(&small) {
        let frame =
            materialize_compact_frame(&message, cohort, BinaryFallbackPreflight::NotNeeded, exact)
                .unwrap_or_else(|error| panic!("{cohort:?}: exact fit refused: {error:?}"));
        // One JSON encode; the binary source also counts its decode.
        assert_eq!(frame.work.json_encodes, 1, "{cohort:?}");
        assert_eq!(
            frame.work.message_pack_decodes,
            u64::from(matches!(cohort, RelayFrameCohort::CompactBinaryFallback)),
            "{cohort:?}"
        );
        let Message::Binary(wire) = frame.frame else {
            panic!("{cohort:?}: expected a binary frame");
        };
        assert_eq!(wire.len(), exact, "{cohort:?}");
        assert!(matches!(
            materialize_compact_frame(
                &message,
                cohort,
                BinaryFallbackPreflight::NotNeeded,
                exact - 1,
            ),
            Err(GameDataMaterializationError::MessageTooLarge { .. })
        ));
    }
}

#[test]
fn relay_cache_encodes_each_compact_cohort_once() {
    let text = compact_text_message(Some(3));
    let cache = RelayFrameCache::for_message(&text).expect("text relay cache");
    assert!(cache.compact_binary.get().is_none());
    let first = materialize_compact_game_data_frame(
        &text,
        GameDataEncoding::Json,
        BinaryFallbackPreflight::NotNeeded,
        Some(&cache),
    )
    .expect("first compact text frame");
    for format in [GameDataEncoding::Json, GameDataEncoding::MessagePack] {
        let reused = materialize_compact_game_data_frame(
            &text,
            format,
            BinaryFallbackPreflight::NotNeeded,
            Some(&cache),
        )
        .expect("reused compact text frame");
        assert_eq!(reused.frame, first.frame);
    }
    // A text relay keeps the compact frame in a slot it already has.
    assert!(cache.compact_binary.get().is_none());
    // The v3 text cohort still gets its own JSON frame.
    let v3 = materialize_game_data_frame(
        &text,
        true,
        GameDataEncoding::Json,
        BinaryFallbackPreflight::NotNeeded,
        Some(&cache),
    )
    .expect("v3 text frame");
    assert!(matches!(v3.frame, Message::Text(_)));

    let binary = compact_binary_message(
        GameDataEncoding::MessagePack,
        vec![0x81, 0xa1, 0x78, 0x01],
        Some(crate::protocol::DeliveryClass::Volatile),
        None,
    );
    let cache = RelayFrameCache::for_message(&binary).expect("binary relay cache");
    assert!(cache.compact_binary.get().is_none());
    for format in [GameDataEncoding::MessagePack, GameDataEncoding::Json] {
        let preflight = preflight_binary_fallback(&binary, format, Some(&cache));
        let first = materialize_compact_game_data_frame(&binary, format, preflight, Some(&cache))
            .expect("first compact binary frame");
        let preflight = preflight_binary_fallback(&binary, format, Some(&cache));
        let reused = materialize_compact_game_data_frame(&binary, format, preflight, Some(&cache))
            .expect("reused compact binary frame");
        assert_eq!(reused.frame, first.frame);
        assert_eq!(reused.work, SerializationWork::default());
    }
    assert!(cache.compact_binary.get().is_some());
}

/// #2049: a v3 JSON fallback of a classified binary payload echoes the
/// class and key on the cached and uncached paths alike; v2 gets neither.
#[test]
fn binary_json_fallback_echoes_class_and_key_for_v3_only() {
    let binary = compact_binary_message(
        GameDataEncoding::MessagePack,
        vec![0x81, 0xa1, 0x78, 0x01],
        Some(crate::protocol::DeliveryClass::Latest),
        Some(7),
    );
    let expected_v3 = format!(
        r#"{{"type":"GameData","data":{{"from_player":"{PLAYER_A_STR}","data":{{"x":1}},"seq":300,"epoch":2,"class":"latest","key":7}}}}"#
    );
    let expected_v2 = format!(
        r#"{{"type":"GameData","data":{{"from_player":"{PLAYER_A_STR}","data":{{"x":1}}}}}}"#
    );
    for (supports_v3, expected) in [(true, &expected_v3), (false, &expected_v2)] {
        let cache = RelayFrameCache::for_message(&binary).expect("binary relay cache");
        for relay_cache in [None, Some(&cache)] {
            let preflight = preflight_binary_fallback(&binary, GameDataEncoding::Json, relay_cache);
            let frame = materialize_game_data_frame(
                &binary,
                supports_v3,
                GameDataEncoding::Json,
                preflight,
                relay_cache,
            )
            .expect("JSON fallback frame");
            assert_eq!(frame.frame, Message::Text(expected.clone().into()));
        }
    }
}

/// #2049: an addressed delivery to a compact recipient is a compact
/// addressed frame; the legacy recipient keeps its prefixed map.
#[test]
fn addressed_delivery_to_compact_recipient_is_a_compact_frame() {
    let recipient = Uuid::from_u128(9);
    let message = ServerMessage::AddressedGameDataBinary {
        room_id: Uuid::from_u128(1),
        from_player: player_a(),
        recipient,
        encoding: GameDataEncoding::MessagePack,
        payload: Bytes::from_static(&[0x81, 0xa1, 0x78, 0x01]),
        receipt: 9,
        epoch: 1,
        sender_index: 3,
        codec: None,
    };
    let compact = RecipientWireProfile::compact(GameDataEncoding::MessagePack);
    let projected = project_outbound_frame(
        &message,
        None,
        &recipient,
        compact,
        BinaryFallbackPreflight::NotNeeded,
        crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE,
    );
    let Ok(OutboundProjection::Frame(Message::Binary(wire))) = projected else {
        panic!("compact addressed frame, got {projected:?}");
    };
    assert_eq!(wire.as_ref(), [0x14, 0x03, 0x09, 0x81, 0xa1, 0x78, 0x01]);

    let legacy = project_outbound_frame(
        &message,
        None,
        &recipient,
        RecipientWireProfile::legacy(true, GameDataEncoding::MessagePack),
        BinaryFallbackPreflight::NotNeeded,
        crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE,
    );
    let Ok(OutboundProjection::Frame(Message::Binary(wire))) = legacy else {
        panic!("legacy addressed frame, got {legacy:?}");
    };
    assert_eq!(wire.first(), Some(&1));
}

/// #2049: lifecycle events carry `sender_index` only to a compact v3
/// recipient.
#[test]
fn sender_index_reaches_only_compact_recipients() {
    let mut player = PlayerInfo {
        id: player_a(),
        name: "Ada".into(),
        is_authority: false,
        is_ready: false,
        connected_at: None,
        connection_info: None,
        epoch: Some(2),
        seq: Some(0),
        sender_index: Some(5),
        region_id: "test".into(),
        game_data_codecs: None,
        game_data_format: None,
    };
    let joined = ServerMessage::PlayerJoined {
        player: player.clone(),
    };
    player.sender_index = Some(6);
    let reconnected = ServerMessage::PlayerReconnected {
        player_id: player_a(),
        epoch: Some(3),
        sender_index: Some(6),
        player: Some(Box::new(player)),
    };
    for message in [&joined, &reconnected] {
        for (supports_v3, compact, expected) in [
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            let recipient = RecipientWireProfile {
                v3: supports_v3,
                format: GameDataEncoding::Json,
                compact,
                codecs: crate::protocol::compact::GameDataCodecSet::EMPTY,
            };
            let event = borrowed_player_event(message, recipient).expect("player event projects");
            let text = serde_json::to_string(&event).expect("player event serializes");
            assert_eq!(
                text.contains("sender_index"),
                expected,
                "v3={supports_v3} compact={compact}: {text}"
            );
        }
    }
}

/// The shared-body derive must be byte-identical to the direct struct
/// serialization for every cohort, payload shape, stamp, class echo, and
/// cohort initialization order: the sibling cohort copies the exact
/// `head + data` bytes and appends only its cohort suffix. This pins the
/// suffix scaffolding (field names, order, integer formatting, and the
/// serde-serialized delivery class) against the envelope structs.
#[test]
fn shared_body_derivation_is_byte_identical_to_direct_serialization() {
    let payloads = [
        serde_json::json!(null),
        serde_json::json!(true),
        serde_json::json!(42),
        serde_json::json!(-1.5),
        serde_json::json!(2.5e300),
        serde_json::json!(18446744073709551615u64),
        serde_json::json!(""),
        serde_json::json!("quote\" backslash\\ newline\n tab\t fish \u{1f41f}"),
        serde_json::json!([]),
        serde_json::json!({}),
        serde_json::json!({
            "a": [1, {"b": null}, true, -0.5],
            "c": "x".repeat(96),
            "d": 18446744073709551615u64,
        }),
    ];
    let class_echoes: [(Option<crate::protocol::DeliveryClass>, Option<u32>); 6] = [
        (None, None),
        (Some(crate::protocol::DeliveryClass::Reliable), None),
        (Some(crate::protocol::DeliveryClass::Latest), Some(7)),
        (Some(crate::protocol::DeliveryClass::Volatile), None),
        (Some(crate::protocol::DeliveryClass::Latest), Some(u32::MAX)),
        // The suffix writer emits fields independently; a key without a
        // class still lands in the exact declaration position.
        (None, Some(9)),
    ];

    for data in payloads {
        let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
        for (seq, epoch) in [(42u64, 3u32), (u64::MAX, u32::MAX)] {
            for (class, key) in class_echoes {
                let legacy = ServerMessage::GameData {
                    from_player: player_a(),
                    data: data.clone(),
                    seq: None,
                    epoch: None,
                    class: None,
                    key: None,
                    sender_index: None,
                };
                let expected_v2_text = serialize_json_frame(&legacy).expect("expected v2 text");

                let message = ServerMessage::GameData {
                    from_player: player_a(),
                    data: data.clone(),
                    seq: Some(seq),
                    epoch: Some(epoch),
                    class,
                    key,
                    sender_index: None,
                };
                let expected_v3_text = serialize_json_frame(&message).expect("expected v3 text");

                for message in text_carriers(&message) {
                    for v3_first in [false, true] {
                        let cache =
                            RelayFrameCache::for_message(&message).expect("text relay cache");
                        let order = if v3_first {
                            [true, false]
                        } else {
                            [false, true]
                        };
                        for supports_v3 in order {
                            let projected = materialize_game_data_frame(
                                &message,
                                supports_v3,
                                GameDataEncoding::Json,
                                BinaryFallbackPreflight::NotNeeded,
                                Some(&cache),
                            )
                            .expect("text cohort projection");
                            let expected = if supports_v3 {
                                &expected_v3_text
                            } else {
                                &expected_v2_text
                            };
                            assert_eq!(
                                projected.frame, *expected,
                                "text cohort (v3_first={v3_first}, supports_v3={supports_v3}) \
                                 wire bytes diverge from the direct serialization"
                            );
                        }
                    }
                }

                // A classified binary relay echoes its class and key in
                // the v3 fallback, whichever cohort fills the cache first.
                let binary = ServerMessage::GameDataBinary {
                    from_player: player_a(),
                    encoding: GameDataEncoding::MessagePack,
                    payload: payload.clone().into(),
                    seq: Some(seq),
                    epoch: Some(epoch),
                    class,
                    key,
                    sender_index: None,
                    codec: None,
                };
                let expected_v3_fallback = serialize_json_frame(&ServerMessage::GameData {
                    from_player: player_a(),
                    data: data.clone(),
                    seq: Some(seq),
                    epoch: Some(epoch),
                    class,
                    key,
                    sender_index: None,
                })
                .expect("expected v3 fallback");

                for v3_first in [false, true] {
                    let cache = RelayFrameCache::for_message(&binary).expect("binary relay cache");
                    let order = if v3_first {
                        [true, false]
                    } else {
                        [false, true]
                    };
                    for supports_v3 in order {
                        let preflight = preflight_binary_fallback(
                            &binary,
                            GameDataEncoding::Json,
                            Some(&cache),
                        );
                        let projected = materialize_game_data_frame(
                            &binary,
                            supports_v3,
                            GameDataEncoding::Json,
                            preflight,
                            Some(&cache),
                        )
                        .expect("fallback cohort projection");
                        let expected = if supports_v3 {
                            &expected_v3_fallback
                        } else {
                            &expected_v2_text
                        };
                        assert_eq!(
                            projected.frame, *expected,
                            "fallback cohort (v3_first={v3_first}, supports_v3={supports_v3}) \
                                 wire bytes diverge from the direct serialization"
                        );
                    }
                }
            }
        }
    }
}

/// The v3 stamp gate on the cached projection must hold regardless of
/// cohort initialization order: an incomplete or zero stamp fails the v3
/// cohort closed even when the stamp-free frozen-v2 sibling already
/// initialized, and the v2 recipient is unaffected.
#[test]
fn cached_projection_gates_v3_stamps_in_both_cohort_orders() {
    let data = serde_json::json!({"tick": 1});
    let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
    for (seq, epoch) in [
        (None, Some(1u32)),
        (Some(1u64), None),
        (Some(0u64), Some(1u32)),
        (Some(1u64), Some(0u32)),
    ] {
        let text = ServerMessage::GameData {
            from_player: player_a(),
            data: data.clone(),
            seq,
            epoch,
            class: None,
            key: None,
            sender_index: None,
        };
        for text in text_carriers(&text) {
            let text_cache = RelayFrameCache::for_message(&text).expect("text relay cache");
            materialize_game_data_frame(
                &text,
                false,
                GameDataEncoding::Json,
                BinaryFallbackPreflight::NotNeeded,
                Some(&text_cache),
            )
            .expect("v2 text cohort is stamp-free");
            assert!(
                matches!(
                    materialize_game_data_frame(
                        &text,
                        true,
                        GameDataEncoding::Json,
                        BinaryFallbackPreflight::NotNeeded,
                        Some(&text_cache),
                    ),
                    Err(GameDataMaterializationError::InvalidV3Stamp)
                ),
                "invalid text stamp {seq:?}/{epoch:?} must fail closed on the cached path"
            );
        }

        let binary = ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: payload.clone().into(),
            seq,
            epoch,
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        let binary_cache = RelayFrameCache::for_message(&binary).expect("binary relay cache");
        let preflight =
            preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&binary_cache));
        materialize_game_data_frame(
            &binary,
            false,
            GameDataEncoding::Json,
            preflight,
            Some(&binary_cache),
        )
        .expect("v2 fallback cohort is stamp-free");
        let preflight =
            preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&binary_cache));
        assert!(
            matches!(
                materialize_game_data_frame(
                    &binary,
                    true,
                    GameDataEncoding::Json,
                    preflight,
                    Some(&binary_cache),
                ),
                Err(GameDataMaterializationError::InvalidV3Stamp)
            ),
            "invalid fallback stamp {seq:?}/{epoch:?} must fail closed on the cached path"
        );
    }
}

/// The derive path enforces the same outbound limit as the direct
/// serialization: a v3 frame derived from a v2 sibling fails exactly when
/// the direct v3 frame would, reports the exact total, and the inclusive
/// boundary still delivers.
#[test]
fn derived_relay_frame_enforces_the_outbound_limit() {
    let data = serde_json::json!({"tick": 1});
    let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
    let binary = ServerMessage::GameDataBinary {
        from_player: player_a(),
        encoding: GameDataEncoding::MessagePack,
        payload: payload.into(),
        seq: Some(7),
        epoch: Some(1),
        class: None,
        key: None,
        sender_index: None,
        codec: None,
    };
    let cache = RelayFrameCache::for_message(&binary).expect("binary relay cache");

    // Reference lengths from full builds at the default limit.
    let preflight = preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&cache));
    let v2 = materialize_game_data_frame(
        &binary,
        false,
        GameDataEncoding::Json,
        preflight,
        Some(&cache),
    )
    .expect("v2 fallback projection");
    let v2_len = match &v2.frame {
        Message::Text(text) => text.len(),
        other => panic!("v2 fallback frame must be text: {other:?}"),
    };
    let uncached_v3 = materialize_game_data_frame(
        &binary,
        true,
        GameDataEncoding::Json,
        preflight_binary_fallback(&binary, GameDataEncoding::Json, None),
        None,
    )
    .expect("direct v3 fallback projection");
    let v3_len = match &uncached_v3.frame {
        Message::Text(text) => text.len(),
        other => panic!("v3 fallback frame must be text: {other:?}"),
    };
    assert!(v3_len > v2_len, "v3 stamp suffix must extend the frame");

    // At the exact total the derived v3 frame delivers; one byte under it
    // fails with the exact size.
    for (max, expect_too_large) in [(v3_len, false), (v3_len - 1, true)] {
        let cache = RelayFrameCache::for_message(&binary).expect("binary relay cache");
        let preflight =
            preflight_binary_fallback_limited(&binary, GameDataEncoding::Json, Some(&cache), max);
        materialize_game_data_frame_limited(
            &binary,
            RecipientWireProfile::legacy(false, GameDataEncoding::Json),
            preflight,
            Some(&cache),
            max,
        )
        .expect("v2 fallback fits the derived-frame limit");
        let preflight =
            preflight_binary_fallback_limited(&binary, GameDataEncoding::Json, Some(&cache), max);
        let derived = materialize_game_data_frame_limited(
            &binary,
            RecipientWireProfile::legacy(true, GameDataEncoding::Json),
            preflight,
            Some(&cache),
            max,
        );
        if expect_too_large {
            assert!(
                matches!(
                    derived,
                    Err(GameDataMaterializationError::MessageTooLarge { size, max: limit })
                        if size == v3_len && limit == max
                ),
                "derived v3 frame must fail with its exact total at limit {max}"
            );
        } else {
            let derived = derived.expect("derived v3 frame fits the exact limit");
            match &derived.frame {
                Message::Text(text) => {
                    assert_eq!(text.len(), v3_len, "derived frame keeps the exact length");
                }
                other => panic!("derived v3 fallback frame must be text: {other:?}"),
            }
        }
    }
}

#[test]
fn wrong_kind_cache_bypasses_binary_preflight_and_materialization() {
    let text = ServerMessage::GameData {
        from_player: player_a(),
        data: serde_json::json!({"kind": "text"}),
        seq: Some(1),
        epoch: Some(1),
        class: None,
        key: None,
        sender_index: None,
    };
    let text_cache = RelayFrameCache::for_message(&text).expect("text relay cache");

    for (index, data) in [
        serde_json::json!({"move": "up", "n": 3}),
        serde_json::json!({"move": "down", "n": 9}),
    ]
    .into_iter()
    .enumerate()
    {
        let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
        let binary = ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: payload.into(),
            seq: Some(index as u64 + 1),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        let expected_preflight = preflight_binary_fallback(&binary, GameDataEncoding::Json, None);
        let expected = materialize_game_data_frame(
            &binary,
            true,
            GameDataEncoding::Json,
            expected_preflight,
            None,
        )
        .expect("uncached fallback projection");

        let mismatched_preflight =
            preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&text_cache));
        let actual = materialize_game_data_frame(
            &binary,
            true,
            GameDataEncoding::Json,
            mismatched_preflight,
            Some(&text_cache),
        )
        .expect("wrong-kind cache must use the uncached projection");

        assert_eq!(actual.frame, expected.frame, "message {index} wire frame");
        assert_eq!(actual.work, expected.work, "message {index} codec work");
    }
}

#[test]
fn relay_cache_attributes_one_decode_across_concurrent_fallback_cohorts() {
    let data = serde_json::json!({"move": "up", "n": 3});
    let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
    let binary = Arc::new(ServerMessage::GameDataBinary {
        from_player: player_a(),
        encoding: GameDataEncoding::MessagePack,
        payload: payload.into(),
        seq: Some(42),
        epoch: Some(3),
        class: None,
        key: None,
        sender_index: None,
        codec: None,
    });
    let cache = Arc::new(RelayFrameCache::for_message(&binary).expect("binary relay cache"));
    let (preflight_ready_tx, preflight_ready_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();

    let delayed_binary = Arc::clone(&binary);
    let delayed_cache = Arc::clone(&cache);
    let delayed = std::thread::spawn(move || {
        let preflight = preflight_binary_fallback(
            delayed_binary.as_ref(),
            GameDataEncoding::Json,
            Some(&delayed_cache),
        );
        preflight_ready_tx
            .send(())
            .expect("test coordinator must observe decoded preflight");
        release_rx
            .recv()
            .expect("test coordinator must release delayed cohort");
        materialize_game_data_frame(
            delayed_binary.as_ref(),
            false,
            GameDataEncoding::Json,
            preflight,
            Some(&delayed_cache),
        )
        .expect("delayed fallback projection")
    });

    preflight_ready_rx
        .recv()
        .expect("first thread must initialize the shared decode");
    let winning_preflight =
        preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&cache));
    let winning = materialize_game_data_frame(
        &binary,
        true,
        GameDataEncoding::Json,
        winning_preflight,
        Some(&cache),
    )
    .expect("winning fallback projection");
    release_tx
        .send(())
        .expect("delayed thread must still be waiting");
    let delayed = delayed.join().expect("delayed projection must not panic");

    assert_ne!(
        winning.frame, delayed.frame,
        "v3 and frozen-v2 fallbacks must initialize distinct wire cohorts"
    );
    assert_eq!(
        winning.work.message_pack_decodes + delayed.work.message_pack_decodes,
        1,
        "the shared MessagePack decode must be attributed exactly once across \
             concurrent v2/v3 fallback initialization"
    );
    assert_eq!(
        winning.work.json_encodes + delayed.work.json_encodes,
        1,
        "exactly one of the two fallback cohorts serializes the shared relay \
             body; the loser derives it byte-identically instead of re-encoding"
    );
}

#[test]
fn relay_cache_initializes_one_frame_across_same_fallback_cohort_race() {
    let data = serde_json::json!({"move": "up", "n": 3});
    let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
    let binary = Arc::new(ServerMessage::GameDataBinary {
        from_player: player_a(),
        encoding: GameDataEncoding::MessagePack,
        payload: payload.into(),
        seq: Some(42),
        epoch: Some(3),
        class: None,
        key: None,
        sender_index: None,
        codec: None,
    });
    let cache = Arc::new(RelayFrameCache::for_message(&binary).expect("binary relay cache"));
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let mut threads = Vec::new();

    for _ in 0..2 {
        let binary = Arc::clone(&binary);
        let cache = Arc::clone(&cache);
        let barrier = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            let preflight =
                preflight_binary_fallback(binary.as_ref(), GameDataEncoding::Json, Some(&cache));
            barrier.wait();
            materialize_game_data_frame(
                binary.as_ref(),
                false,
                GameDataEncoding::Json,
                preflight,
                Some(&cache),
            )
            .expect("racing fallback projection")
        }));
    }

    barrier.wait();
    let frames: [MaterializedFrame; 2] = threads
        .into_iter()
        .map(|thread| thread.join().expect("fallback projection must not panic"))
        .collect::<Vec<_>>()
        .try_into()
        .expect("exactly two fallback projections");
    let [left, right] = frames;
    assert_eq!(left.frame, right.frame);
    assert_eq!(
        [&left, &right]
            .into_iter()
            .map(|frame| frame.work.json_encodes)
            .sum::<u64>(),
        1,
        "one same-cohort racer must initialize the JSON frame"
    );
    assert_eq!(
        [&left, &right]
            .into_iter()
            .map(|frame| frame.work.message_pack_decodes)
            .sum::<u64>(),
        1,
        "the shared MessagePack decode must be attributed exactly once"
    );
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

struct SerializationFailure;

impl Serialize for SerializationFailure {
    fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        Err(serde::ser::Error::custom(
            "intentional serialization failure",
        ))
    }
}

#[test]
fn json_serialization_failure_is_not_a_successful_frame() {
    let error = serialize_json_text(&SerializationFailure)
        .expect_err("a serializer failure must propagate to the send path");
    assert!(error
        .to_string()
        .contains("intentional serialization failure"));
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct DecodedLegacyBinaryGameDataFrame {
    from_player: PlayerId,
    encoding: GameDataEncoding,
    #[serde(with = "serde_bytes")]
    payload: Vec<u8>,
}

#[test]
fn binary_game_data_encoder_emits_bare_message_pack_frame() {
    let payload = Bytes::from_static(&[0x01, 0x02, 0x03, 0x04]);
    // Pre-v3 form (`seq`/`epoch` both None): bytes are FROZEN — they must
    // never drift, v3 or not (pre-v3 recipients keep receiving exactly this
    // frame).
    let wire = encode_binary_game_data(
        player_a(),
        GameDataEncoding::MessagePack,
        &payload,
        None,
        None,
    )
    .expect("production binary encode");

    assert_eq!(
            hex(&wire),
            "83ab66726f6d5f706c61796572c41000112233445566778899aabbccddeeffa8656e636f64696e67ac6d6573736167655f7061636ba77061796c6f6164c40401020304",
            "binary wire frame drift (BREAKING v2 wire change?)"
        );

    let decoded: DecodedLegacyBinaryGameDataFrame =
        rmp_serde::from_slice(&wire).expect("bare binary frame decodes");
    assert_eq!(
        decoded,
        DecodedLegacyBinaryGameDataFrame {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: payload.to_vec(),
        }
    );

    let frame = LegacyBinaryGameDataFrame {
        from_player: player_a(),
        encoding: GameDataEncoding::MessagePack,
        payload: &payload,
    };
    assert_eq!(
        serde_json::to_value(frame).expect("json value"),
        serde_json::json!({
            "from_player": PLAYER_A_STR,
            "encoding": "message_pack",
            "payload": [1, 2, 3, 4]
        }),
        "binary frame field-name/casing drift (BREAKING v2 wire change?)"
    );
}

/// V3 uses the same mandatory envelope for every opaque payload encoding.
/// MessagePack remains byte-identical to its previously stamped form.
#[test]
fn binary_game_data_encoder_envelopes_every_v3_encoding() {
    let payload = Bytes::from_static(&[0x01, 0x02, 0x03, 0x04]);
    let cases = [
            (
                GameDataEncoding::Json,
                "85ab66726f6d5f706c61796572c41000112233445566778899aabbccddeeffa8656e636f64696e67a46a736f6ea77061796c6f6164c40401020304a373657107a565706f636803",
            ),
            (
                GameDataEncoding::MessagePack,
                "85ab66726f6d5f706c61796572c41000112233445566778899aabbccddeeffa8656e636f64696e67ac6d6573736167655f7061636ba77061796c6f6164c40401020304a373657107a565706f636803",
            ),
            (
                GameDataEncoding::Rkyv,
                "85ab66726f6d5f706c61796572c41000112233445566778899aabbccddeeffa8656e636f64696e67a4726b7976a77061796c6f6164c40401020304a373657107a565706f636803",
            ),
        ];

    for (encoding, expected_hex) in cases {
        let wire = encode_binary_game_data(player_a(), encoding, &payload, Some(7), Some(3))
            .expect("production binary encode with stamp");
        assert_eq!(
            hex(&wire),
            expected_hex,
            "v3 {encoding:?} binary wire frame drift (BREAKING v3 wire change?)"
        );

        let decoded = decode_v3_binary_game_data(&wire).expect("strict v3 binary envelope decodes");
        assert_eq!(
            decoded,
            DecodedV3BinaryGameDataFrame {
                from_player: player_a(),
                encoding,
                payload: payload.to_vec(),
                seq: 7,
                epoch: 3,
            }
        );
    }

    let frame = V3BinaryGameDataFrame {
        from_player: player_a(),
        encoding: GameDataEncoding::MessagePack,
        payload: &payload,
        seq: 7,
        epoch: 3,
    };
    assert_eq!(
        serde_json::to_value(frame).expect("json value"),
        serde_json::json!({
            "from_player": PLAYER_A_STR,
            "encoding": "message_pack",
            "payload": [1, 2, 3, 4],
            "seq": 7,
            "epoch": 3
        }),
        "v3 binary frame field-name/casing drift (BREAKING v3 wire change?)"
    );
}

#[test]
fn binary_game_data_encoder_matches_named_encoding_at_bin_boundaries() {
    for payload_len in [0, 255, 256, 65_535, 65_536] {
        let payload = Bytes::from(vec![0xa5; payload_len]);
        let legacy = LegacyBinaryGameDataFrame {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: &payload,
        };
        assert_eq!(
            encode_binary_game_data(
                player_a(),
                GameDataEncoding::MessagePack,
                &payload,
                None,
                None,
            )
            .expect("preallocated legacy binary encode")
            .as_ref(),
            rmp_serde::to_vec_named(&legacy)
                .expect("reference legacy binary encode")
                .as_slice(),
            "legacy payload length {payload_len} changed named MessagePack bytes"
        );

        for encoding in [
            GameDataEncoding::Json,
            GameDataEncoding::MessagePack,
            GameDataEncoding::Rkyv,
        ] {
            let v3 = V3BinaryGameDataFrame {
                from_player: player_a(),
                encoding,
                payload: &payload,
                seq: u64::MAX,
                epoch: u32::MAX,
            };
            assert_eq!(
                encode_binary_game_data(
                    player_a(),
                    encoding,
                    &payload,
                    Some(u64::MAX),
                    Some(u32::MAX),
                )
                .expect("preallocated v3 binary encode")
                .as_ref(),
                rmp_serde::to_vec_named(&v3)
                    .expect("reference v3 binary encode")
                    .as_slice(),
                "v3 {encoding:?} payload length {payload_len} changed named MessagePack bytes"
            );
        }
    }
}

// Miri skips the near-limit serializer boundary tests below: they are pure
// serde_json byte-exactness/capacity assertions over tens of thousands of
// elements (no unsafe, no concurrency), and interpreting them costs
// minutes each for zero additional UB coverage. Native CI runs them at
// full size.
#[test]
#[cfg_attr(miri, ignore)]
fn json_fallback_preallocation_preserves_wire_bytes_across_growth_paths() {
    let data = serde_json::json!({
        "escaped": "\"\\\n".repeat(300),
        "values": [0, 1, 127, 128, 255, 256, u32::MAX],
    });
    let fallback = BorrowedGameDataEnvelope::new(
        player_a(),
        &data,
        RelayStampEcho {
            seq: Some(7),
            epoch: Some(3),
            class: None,
            key: None,
        },
    );
    let expected = serialize_json_frame(&fallback).expect("reference JSON fallback encode");

    for estimated_payload_len in [0, 1, 127, 128, 255, 256, 1_024, 4_096] {
        assert_eq!(
            serialize_json_fallback_frame(&fallback, estimated_payload_len)
                .expect("preallocated JSON fallback encode"),
            expected,
            "estimated payload length {estimated_payload_len} changed JSON fallback bytes"
        );
    }
}

#[test]
fn json_relay_preallocation_preserves_wire_bytes_across_value_shapes() {
    let cases = [
        ("null", serde_json::Value::Null),
        ("empty object", serde_json::json!({})),
        ("empty array", serde_json::json!([])),
        (
            "nested gameplay state",
            serde_json::json!({
                "entity": 42,
                "position": [123.25, -87.5, 9.75],
                "active": true,
                "children": [{"id": 1}, {"id": 2}],
            }),
        ),
        (
            "escape-heavy unicode",
            serde_json::json!({"text": "\"\\\n\u{0000}🦀".repeat(300)}),
        ),
    ];

    for (description, data) in cases {
        let message = ServerMessage::GameData {
            from_player: player_a(),
            data: data.clone(),
            seq: Some(u64::MAX),
            epoch: Some(u32::MAX),
            class: Some(crate::protocol::DeliveryClass::Reliable),
            key: None,
            sender_index: None,
        };
        assert_eq!(
            serialize_json_relay_frame(&message, &data).expect("preallocated JSON relay encode"),
            serialize_json_frame(&message).expect("reference JSON relay encode"),
            "{description} changed JSON relay wire bytes"
        );
        let raw = materialize_game_data_frame(
            &raw_twin(&message),
            true,
            GameDataEncoding::Json,
            BinaryFallbackPreflight::NotNeeded,
            None,
        )
        .expect("raw relay frame");
        assert_eq!(
            raw.frame,
            serialize_json_frame(&message).expect("reference JSON relay encode"),
            "{description} changed raw relay wire bytes"
        );
    }
}

#[test]
fn json_relay_estimate_budget_charges_float_uncertainty() {
    let representative_float_count = serde_json::Value::Array(vec![serde_json::json!(123.25); 7]);
    assert!(
        estimated_json_value_len(&representative_float_count).is_some(),
        "the representative relay's seven floats must retain pre-sizing"
    );

    let last_pre_sized_float_array = serde_json::Value::Array(vec![serde_json::json!(123.25); 10]);
    assert!(
        estimated_json_value_len(&last_pre_sized_float_array).is_some(),
        "ten floats fit the uncertainty-weighted work budget"
    );

    let first_fallback_float_array = serde_json::Value::Array(vec![serde_json::json!(123.25); 11]);
    assert!(
        estimated_json_value_len(&first_fallback_float_array).is_none(),
        "eleven floats must use the one-pass reference serializer"
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn numeric_dense_near_limit_json_relay_does_not_retain_amplified_capacity() {
    const DEFAULT_MESSAGE_LIMIT: usize = 64 * 1_024;

    let data = serde_json::Value::Array(vec![serde_json::json!(0); 30_000]);
    let message = ServerMessage::GameData {
        from_player: player_a(),
        data: data.clone(),
        seq: Some(u64::MAX),
        epoch: Some(u32::MAX),
        class: Some(crate::protocol::DeliveryClass::Reliable),
        key: None,
        sender_index: None,
    };
    let expected = serialize_json_frame(&message).expect("reference JSON relay encode");
    let actual =
        serialize_json_relay_frame(&message, &data).expect("preallocated JSON relay encode");
    assert_eq!(actual, expected, "numeric-dense relay changed wire bytes");

    let Message::Text(text) = actual else {
        panic!("JSON relay must produce a text frame");
    };
    let wire_len = text.len();
    assert!(
        (60_000..=DEFAULT_MESSAGE_LIMIT).contains(&wire_len),
        "fixture must remain near the default message limit, got {wire_len} bytes"
    );
    let retained_capacity = Bytes::from(text)
        .try_into_mut()
        .expect("sole-owner text frame must expose its retained allocation")
        .capacity();
    assert!(
        retained_capacity <= DEFAULT_MESSAGE_LIMIT,
        "numeric-dense {wire_len}-byte relay retained {retained_capacity} bytes"
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn escape_dense_near_limit_json_relay_does_not_retain_growth_slack() {
    const DEFAULT_MESSAGE_LIMIT: usize = 64 * 1_024;

    let data = serde_json::json!({"text": "\u{0000}".repeat(10_000)});
    let message = ServerMessage::GameData {
        from_player: player_a(),
        data: data.clone(),
        seq: Some(u64::MAX),
        epoch: Some(u32::MAX),
        class: Some(crate::protocol::DeliveryClass::Reliable),
        key: None,
        sender_index: None,
    };
    let expected = serialize_json_frame(&message).expect("reference JSON relay encode");
    let actual =
        serialize_json_relay_frame(&message, &data).expect("preallocated JSON relay encode");
    assert_eq!(actual, expected, "escape-dense relay changed wire bytes");

    let Message::Text(text) = actual else {
        panic!("JSON relay must produce a text frame");
    };
    let wire_len = text.len();
    assert!(
        (60_000..=DEFAULT_MESSAGE_LIMIT).contains(&wire_len),
        "fixture must remain near the default message limit, got {wire_len} bytes"
    );
    let retained_capacity = Bytes::from(text)
        .try_into_mut()
        .expect("sole-owner text frame must expose its retained allocation")
        .capacity();
    assert!(
        retained_capacity <= wire_len.saturating_add(JSON_RELAY_HEADROOM),
        "escape-dense {wire_len}-byte relay retained {retained_capacity} bytes"
    );
}

#[test]
fn json_fallback_capacity_overflow_is_reported() {
    for payload_len in [isize::MAX as usize, usize::MAX] {
        let error = serialize_json_fallback_frame(&0_u8, payload_len)
            .expect_err("capacity overflow must fail before allocation");
        assert!(error.contains("capacity overflow"));
    }
}

#[test]
fn binary_frame_capacity_overflow_is_reported() {
    for payload_len in [isize::MAX as usize, usize::MAX] {
        let error = encode_named_binary_frame(&0_u8, payload_len)
            .expect_err("capacity overflow must fail before allocation");
        assert!(error.contains("capacity overflow"));
    }

    let mut bytes = Vec::new();
    let error = FallibleVecWriter::new(&mut bytes, "binary")
        .reserve_for_write(usize::MAX)
        .expect_err("writer length overflow must not be reported as allocation failure");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("capacity overflow"));
}

#[test]
fn binary_frame_growth_preserves_named_encoding() {
    let body = "x".repeat(256);
    assert_eq!(
        encode_named_binary_frame(&body, 0).expect("fallible growth encode"),
        rmp_serde::to_vec_named(&body).expect("reference growth encode")
    );
}

#[test]
fn v2_raw_binary_encodings_return_payload_unchanged() {
    let payload = Bytes::from_static(br#"{"move":"up"}"#);

    // Issue #627: rkyv and protobuf join JSON as opaque v2 passthrough
    // encodings — the shared payload allocation must reach the socket
    // unmodified and zero-copy.
    for encoding in [
        GameDataEncoding::Json,
        GameDataEncoding::Rkyv,
        GameDataEncoding::Protobuf,
    ] {
        assert_eq!(
            encode_binary_game_data(player_a(), encoding, &payload, None, None)
                .expect("v2 raw passthrough"),
            payload
        );
        let projected = encode_binary_game_data(player_a(), encoding, &payload, None, None)
            .expect("v2 raw passthrough");
        assert_eq!(
            projected.as_ptr(),
            payload.as_ptr(),
            "v2 raw passthrough must reuse the shared payload allocation"
        );
    }
}

#[test]
fn binary_delivery_stamp_must_be_complete_and_nonzero() {
    let payload = Bytes::from_static(b"opaque");
    for (seq, epoch) in [
        (Some(1), None),
        (None, Some(1)),
        (Some(0), Some(1)),
        (Some(1), Some(0)),
    ] {
        assert!(
            encode_binary_game_data(player_a(), GameDataEncoding::Json, &payload, seq, epoch,)
                .is_err(),
            "invalid stamp {seq:?}/{epoch:?} was accepted"
        );
    }
}

/// The borrowed pre-v3 shadow must serialize byte-identically to the enum
/// with `seq: None` — this is what keeps pre-v3 recipients' text frames
/// unchanged when the shared broadcast `Arc` carries a stamp.
#[test]
fn legacy_game_data_envelope_matches_enum_bytes_without_seq() {
    let data = serde_json::json!({ "move": "up", "n": 3 });
    let legacy = LegacyGameDataEnvelope::new(player_a(), &data);
    let enum_form = crate::protocol::ServerMessage::GameData {
        from_player: player_a(),
        data: data.clone(),
        seq: None,
        epoch: None,
        class: None,
        key: None,
        sender_index: None,
    };

    let legacy_json = serde_json::to_string(&legacy).expect("legacy json");
    let enum_json = serde_json::to_string(&enum_form).expect("enum json");
    assert_eq!(
        legacy_json, enum_json,
        "pre-v3 shadow must be byte-identical to the unstamped enum form"
    );
    assert_eq!(
        legacy_json,
        format!(
            r#"{{"type":"GameData","data":{{"from_player":"{PLAYER_A_STR}","data":{{"move":"up","n":3}}}}}}"#
        ),
        "pre-v3 GameData text frame drift (BREAKING v2 wire change?)"
    );

    // And the stamped enum form differs ONLY by the trailing seq + epoch
    // keys (production always pairs them for a v3 recipient).
    let stamped = crate::protocol::ServerMessage::GameData {
        from_player: player_a(),
        data,
        seq: Some(42),
        epoch: Some(3),
        class: None,
        key: None,
        sender_index: None,
    };
    let stamped_json = serde_json::to_string(&stamped).expect("stamped json");
    assert_eq!(
        stamped_json,
        format!(
            r#"{{"type":"GameData","data":{{"from_player":"{PLAYER_A_STR}","data":{{"move":"up","n":3}},"seq":42,"epoch":3}}}}"#
        ),
        "v3 GameData text frame drift (BREAKING v3 wire change?)"
    );
}

/// The `GameDataRaw` twin of a text `GameData` message. Its payload is
/// in serde_json's own form, so both carriers must give the same frames.
fn raw_twin(message: &ServerMessage) -> ServerMessage {
    match message {
        ServerMessage::GameData {
            from_player,
            data,
            seq,
            epoch,
            class,
            key,
            sender_index,
        } => ServerMessage::GameDataRaw {
            from_player: *from_player,
            data: serde_json::value::to_raw_value(data).expect("raw twin payload"),
            seq: *seq,
            epoch: *epoch,
            class: *class,
            key: *key,
            sender_index: *sender_index,
        },
        other => panic!("a raw twin needs text GameData, got {other:?}"),
    }
}

/// A text `GameData` message and its `GameDataRaw` twin.
fn text_carriers(message: &ServerMessage) -> [ServerMessage; 2] {
    [message.clone(), raw_twin(message)]
}

/// The JSON encodes of one full text frame build: one for `GameData`,
/// none for `GameDataRaw`, which joins its parts without serde.
fn text_frame_json_encodes(message: &ServerMessage) -> u64 {
    u64::from(matches!(message, ServerMessage::GameData { .. }))
}

/// Materialize `message` for one cohort with a fresh relay cache. With
/// `derive`, the sibling cohort goes first, so this cohort derives its
/// frame from the sibling's frame when that frame fits.
fn raw_frame_with_fresh_cache(
    message: &ServerMessage,
    supports_v3: bool,
    derive: bool,
    max: usize,
) -> Result<MaterializedFrame, GameDataMaterializationError> {
    let cache = RelayFrameCache::for_message(message).expect("raw cache");
    let relay_cache = if derive {
        // A sibling that does not fit leaves its slot unusable for
        // derivation; the caller checks which case it gets.
        drop(materialize_game_data_frame_limited(
            message,
            RecipientWireProfile::legacy(!supports_v3, GameDataEncoding::Json),
            BinaryFallbackPreflight::NotNeeded,
            Some(&cache),
            max,
        ));
        Some(&cache)
    } else {
        None
    };
    materialize_game_data_frame_limited(
        message,
        RecipientWireProfile::legacy(supports_v3, GameDataEncoding::Json),
        BinaryFallbackPreflight::NotNeeded,
        relay_cache,
        max,
    )
}

/// The frame size limit is the exact frame length, on the direct and the
/// derived path, in both cohorts.
#[test]
fn raw_game_data_frame_limit_is_the_exact_frame_length() {
    let message = raw_game_data(
        r#"{"b": [1, 2.50], "a": "x"}"#,
        Some(42),
        Some(3),
        Some(crate::protocol::DeliveryClass::Latest),
        Some(9),
    );
    for supports_v3 in [false, true] {
        let frame = raw_frame_with_fresh_cache(&message, supports_v3, false, usize::MAX)
            .expect("raw text frame");
        let len = text_of(&frame).len();
        let below = len.checked_sub(1).expect("non-empty frame");
        for derive in [false, true] {
            let at_limit = raw_frame_with_fresh_cache(&message, supports_v3, derive, len)
                .expect("a frame at the limit is sent");
            assert_eq!(at_limit.frame, frame.frame);
            match raw_frame_with_fresh_cache(&message, supports_v3, derive, below) {
                Err(GameDataMaterializationError::MessageTooLarge { size, max }) => {
                    assert_eq!((size, max), (len, below));
                }
                other => panic!("expected MessageTooLarge, got {:?}", other.map(|f| f.frame)),
            }
        }
    }
}

/// A raw frame keeps no spare capacity, on the direct and the derived
/// path.
#[test]
fn raw_game_data_frames_have_exact_capacity() {
    let payload = format!(r#"{{"text":"{}"}}"#, "x".repeat(4_096));
    let message = raw_game_data(&payload, Some(u64::MAX), Some(u32::MAX), None, None);
    for supports_v3 in [false, true] {
        for derive in [false, true] {
            // The fresh cache is gone when this returns, so the frame
            // owns its buffer alone.
            let frame = raw_frame_with_fresh_cache(&message, supports_v3, derive, usize::MAX)
                .expect("raw text frame");
            let Message::Text(text) = frame.frame else {
                panic!("raw relay must produce a text frame");
            };
            let len = text.len();
            let capacity = Bytes::from(text)
                .try_into_mut()
                .expect("sole-owner text frame must expose its allocation")
                .capacity();
            assert_eq!(capacity, len, "v3={supports_v3}, derive={derive}");
        }
    }
}

mod raw_frame_properties {
    use super::*;
    use proptest::prelude::*;

    fn json_value() -> impl Strategy<Value = serde_json::Value> {
        let leaf = prop_oneof![
            Just(serde_json::Value::Null),
            any::<bool>().prop_map(serde_json::Value::Bool),
            any::<i64>().prop_map(serde_json::Value::from),
            (-1.0e300f64..1.0e300).prop_map(serde_json::Value::from),
            ".{0,12}".prop_map(serde_json::Value::String),
        ];
        leaf.prop_recursive(3, 24, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(serde_json::Value::Array),
                prop::collection::vec(("[a-z\"\\\\]{0,4}", inner), 0..4).prop_map(|entries| {
                    serde_json::Value::Object(entries.into_iter().collect())
                }),
            ]
        })
    }

    fn class() -> impl Strategy<Value = Option<crate::protocol::DeliveryClass>> {
        prop_oneof![
            Just(None),
            Just(Some(crate::protocol::DeliveryClass::Reliable)),
            Just(Some(crate::protocol::DeliveryClass::Latest)),
            Just(Some(crate::protocol::DeliveryClass::Volatile)),
        ]
    }

    proptest! {
        /// Each raw frame, built directly or derived from its sibling
        /// cohort, equals serde's form of the same message: the full
        /// form for a v3 recipient, and the form with no v3 fields for
        /// a pre-v3 recipient. Pretty payloads keep their whitespace.
        #[test]
        #[cfg_attr(miri, ignore)]
        fn raw_frames_equal_the_serde_form(
            sender in any::<u128>(),
            value in json_value(),
            pretty in any::<bool>(),
            seq in prop::option::of(0u64..=u64::MAX),
            epoch in prop::option::of(0u32..=u32::MAX),
            class in class(),
            key in prop::option::of(any::<u32>()),
            v3_first in any::<bool>(),
        ) {
            let payload = if pretty {
                serde_json::to_string_pretty(&value)
            } else {
                serde_json::to_string(&value)
            }
            .expect("payload text");
            let raw = |seq, epoch, class, key| ServerMessage::GameDataRaw {
                from_player: Uuid::from_u128(sender),
                data: serde_json::value::RawValue::from_string(payload.clone())
                    .expect("raw payload"),
                seq,
                epoch,
                class,
                key,
                sender_index: None,
            };
            let message = raw(seq, epoch, class, key);
            let v2 = serde_json::to_string(&raw(None, None, None, None)).expect("v2 form");
            let v3 = serde_json::to_string(&message).expect("v3 form");
            let stamped = matches!((seq, epoch), (Some(seq), Some(epoch)) if seq != 0 && epoch != 0);
            let cache = RelayFrameCache::for_message(&message).expect("raw cache");
            let order = if v3_first { [true, false] } else { [false, true] };
            for supports_v3 in order {
                for relay_cache in [None, Some(&cache)] {
                    let frame = materialize_game_data_frame(
                        &message,
                        supports_v3,
                        GameDataEncoding::Json,
                        BinaryFallbackPreflight::NotNeeded,
                        relay_cache,
                    );
                    match (supports_v3, stamped, frame) {
                        (false, _, Ok(frame)) => prop_assert_eq!(text_of(&frame), v2.as_str()),
                        (true, true, Ok(frame)) => prop_assert_eq!(text_of(&frame), v3.as_str()),
                        (true, false, Err(GameDataMaterializationError::InvalidV3Stamp)) => {}
                        (supports_v3, stamped, other) => prop_assert!(
                            false,
                            "v3={} stamped={} gave {:?}",
                            supports_v3,
                            stamped,
                            other.map(|frame| frame.frame)
                        ),
                    }
                }
            }
        }
    }
}

fn raw_game_data(
    payload: &str,
    seq: Option<u64>,
    epoch: Option<u32>,
    class: Option<crate::protocol::DeliveryClass>,
    key: Option<u32>,
) -> ServerMessage {
    ServerMessage::GameDataRaw {
        from_player: player_a(),
        data: serde_json::value::RawValue::from_string(payload.to_owned())
            .expect("raw payload fixture"),
        seq,
        epoch,
        class,
        key,
        sender_index: None,
    }
}

fn text_of(frame: &MaterializedFrame) -> &str {
    match &frame.frame {
        Message::Text(text) => text.as_str(),
        other => panic!("expected a text frame, got {other:?}"),
    }
}

/// For a payload that is already in serde_json's own form (sorted keys,
/// compact), `GameDataRaw` produces the same frames as `GameData` in
/// every text cohort, with and without the relay cache, with no codec
/// work.
/// Like `GameData`, it is a text frame for every recipient format.
#[test]
fn raw_game_data_frames_match_game_data_frames_for_a_canonical_payload() {
    let value = serde_json::json!({"move": "up", "n": 3, "v": [1.5, -2, null]});
    let canonical = serde_json::to_string(&value).expect("canonical payload");
    let stamps = [
        (None, None, None, None),
        (Some(42), Some(3), None, None),
        (
            Some(42),
            Some(3),
            Some(crate::protocol::DeliveryClass::Latest),
            Some(9),
        ),
    ];
    for (seq, epoch, class, key) in stamps {
        let typed = ServerMessage::GameData {
            from_player: player_a(),
            data: value.clone(),
            seq,
            epoch,
            class,
            key,
            sender_index: None,
        };
        let raw = raw_game_data(&canonical, seq, epoch, class, key);
        assert_eq!(
            serde_json::to_string(&raw).expect("raw serialize"),
            serde_json::to_string(&typed).expect("typed serialize")
        );
        let formats = [
            GameDataEncoding::Json,
            GameDataEncoding::MessagePack,
            GameDataEncoding::Rkyv,
        ];
        for (order, format) in [[false, true], [true, false]]
            .into_iter()
            .flat_map(|order| formats.map(|format| (order, format)))
        {
            let typed_cache = RelayFrameCache::for_message(&typed).expect("typed cache");
            let raw_cache = RelayFrameCache::for_message(&raw).expect("raw cache");
            for supports_v3 in order {
                for (typed_cache, raw_cache) in
                    [(None, None), (Some(&typed_cache), Some(&raw_cache))]
                {
                    let typed_frame = materialize_game_data_frame(
                        &typed,
                        supports_v3,
                        format,
                        BinaryFallbackPreflight::NotNeeded,
                        typed_cache,
                    );
                    let raw_frame = materialize_game_data_frame(
                        &raw,
                        supports_v3,
                        format,
                        BinaryFallbackPreflight::NotNeeded,
                        raw_cache,
                    );
                    match (typed_frame, raw_frame) {
                        (Ok(typed_frame), Ok(raw_frame)) => {
                            assert!(matches!(raw_frame.frame, Message::Text(_)));
                            assert_eq!(raw_frame.frame, typed_frame.frame);
                            assert_eq!(raw_frame.work, SerializationWork::default());
                        }
                        (Err(typed_error), Err(raw_error)) => {
                            assert_eq!(format!("{raw_error:?}"), format!("{typed_error:?}"));
                        }
                        (typed_frame, raw_frame) => panic!(
                            "cohorts disagree: typed {:?}, raw {:?}",
                            typed_frame.map(|frame| frame.frame),
                            raw_frame.map(|frame| frame.frame)
                        ),
                    }
                }
            }
        }
    }
}

/// `GameDataRaw` writes its payload as received: key order, whitespace,
/// and number spelling survive in both cohorts, also when the v2 frame
/// derives from the cached v3 frame.
#[test]
fn raw_game_data_frames_keep_the_payload_text() {
    let payload = r#"{"z":1, "a":[1.50,2E0,-0.0],"m":{"y":true,"b":null}}"#;
    let message = raw_game_data(payload, Some(42), Some(3), None, None);
    let v3 = format!(
        r#"{{"type":"GameData","data":{{"from_player":"{PLAYER_A_STR}","data":{payload},"seq":42,"epoch":3}}}}"#
    );
    let v2 = format!(
        r#"{{"type":"GameData","data":{{"from_player":"{PLAYER_A_STR}","data":{payload}}}}}"#
    );
    let cache = RelayFrameCache::for_message(&message).expect("raw cache");
    for (supports_v3, cache, expected) in [
        (true, None, &v3),
        (false, None, &v2),
        (true, Some(&cache), &v3),
        (false, Some(&cache), &v2),
    ] {
        let frame = materialize_game_data_frame(
            &message,
            supports_v3,
            GameDataEncoding::Json,
            BinaryFallbackPreflight::NotNeeded,
            cache,
        )
        .expect("raw text frame");
        assert_eq!(text_of(&frame), expected.as_str());
    }
    // The socket projection takes the same path, so a pre-v3 recipient
    // never sees the stamps.
    for (supports_v3, expected) in [(true, &v3), (false, &v2)] {
        match project_outbound_frame(
            &message,
            None,
            &PlayerId::from_u128(99),
            RecipientWireProfile::legacy(supports_v3, GameDataEncoding::Json),
            BinaryFallbackPreflight::NotNeeded,
            1 << 20,
        ) {
            Ok(OutboundProjection::Frame(Message::Text(text))) => {
                assert_eq!(text.as_str(), expected.as_str());
            }
            other => panic!("expected a text frame, got {other:?}"),
        }
    }
}

/// The wire form of `GameDataRaw` reads back as `GameData`; nothing
/// deserializes into the raw carrier.
#[test]
fn raw_game_data_reads_back_as_game_data() {
    let message = raw_game_data(r#"{"b":2,"a":1}"#, Some(7), Some(1), None, None);
    let wire = serde_json::to_string(&message).expect("raw serialize");
    match serde_json::from_str::<ServerMessage>(&wire).expect("wire parse") {
        ServerMessage::GameData {
            from_player,
            data,
            seq,
            epoch,
            class,
            key,
            ..
        } => {
            assert_eq!(from_player, player_a());
            assert_eq!(data, serde_json::json!({"a": 1, "b": 2}));
            assert_eq!((seq, epoch, class, key), (Some(7), Some(1), None, None));
        }
        other => panic!("expected GameData, got {other:?}"),
    }
}
