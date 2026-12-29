use super::*;
use crate::protocol::raw_relay::PAYLOAD_MAX_DEPTH;
use proptest::prelude::*;
use rmp::encode::{
    write_bin, write_bin_len, write_map_len, write_sint, write_str, write_u32, write_uint,
};

/// N `fixarray(1)` markers followed by one `nil` leaf: a chain exactly
/// `levels` containers deep, one byte per level.
fn chain(levels: usize) -> Vec<u8> {
    let mut wire = vec![0x91u8; levels];
    wire.push(0xc0);
    wire
}

#[test]
fn depth_scanner_matches_the_limit_boundary() {
    for levels in 0..=MSGPACK_MAX_NESTING_DEPTH {
        assert!(
            msgpack_depth_within(&chain(levels), MSGPACK_MAX_NESTING_DEPTH),
            "depth {levels} must be accepted"
        );
    }
    for levels in MSGPACK_MAX_NESTING_DEPTH + 1..MSGPACK_MAX_NESTING_DEPTH + 32 {
        assert!(
            !msgpack_depth_within(&chain(levels), MSGPACK_MAX_NESTING_DEPTH),
            "depth {levels} must be refused"
        );
    }
}

/// Map entries cost two sibling slots (key + value); the boundary pins
/// the doubled counting so a regression cannot under-count map depth.
#[test]
fn depth_scanner_counts_map_entries_as_two_slots() {
    // fixmap(1) chain: one entry whose key is nil and whose value is the
    // next map. Each level costs exactly one map container.
    let map_chain = |levels: usize| {
        let mut wire = Vec::new();
        for _ in 0..levels {
            wire.push(0x81); // fixmap(1)
            wire.push(0xc0); // nil key
        }
        wire.push(0xc0); // nil value at the innermost level
        wire
    };
    assert!(msgpack_depth_within(
        &map_chain(MSGPACK_MAX_NESTING_DEPTH),
        MSGPACK_MAX_NESTING_DEPTH
    ));
    assert!(!msgpack_depth_within(
        &map_chain(MSGPACK_MAX_NESTING_DEPTH + 1),
        MSGPACK_MAX_NESTING_DEPTH
    ));
    // An ext payload's bytes are opaque: a following sibling at the same
    // depth is scanned, not swallowed by the ext skip.
    let mut wire = vec![0x92]; // fixarray(2)
    wire.extend_from_slice(&[0xc7, 0x02, 0x00, 0x01, 0xff]); // ext8 len 2
    wire.push(0x90); // second element: empty array, depth 2
    assert!(msgpack_depth_within(&wire, MSGPACK_MAX_NESTING_DEPTH));
}

#[test]
fn depth_scanner_accepts_shallow_wires_and_skips_payload_bytes() {
    let mut wire = Vec::new();
    write_map_len(&mut wire, 2).unwrap();
    write_str(&mut wire, "payload").unwrap();
    write_bin(&mut wire, &[0x91, 0x91, 0x91]).unwrap();
    write_str(&mut wire, "seq").unwrap();
    write_uint(&mut wire, 7).unwrap();
    wire.push(0xca); // f32 0.0
    wire.extend_from_slice(&[0; 4]);
    wire.push(0xd4); // fixext1
    wire.extend_from_slice(&[0x00, 0xff]);
    assert!(msgpack_depth_within(&wire, MSGPACK_MAX_NESTING_DEPTH));
    // Container-looking bytes inside skipped payloads never count.
    assert!(msgpack_depth_within(
        &[0xa3, 0x91, 0x91, 0x91],
        MSGPACK_MAX_NESTING_DEPTH
    ));
    // Empty and scalar roots.
    assert!(msgpack_depth_within(&[], MSGPACK_MAX_NESTING_DEPTH));
    assert!(msgpack_depth_within(&[0xc0], MSGPACK_MAX_NESTING_DEPTH));
    assert!(msgpack_depth_within(&[0x2a], MSGPACK_MAX_NESTING_DEPTH));
    assert!(msgpack_depth_within(&[0xff], MSGPACK_MAX_NESTING_DEPTH));
    // An empty container counts as one level, then closes.
    assert!(msgpack_depth_within(&[0x90], MSGPACK_MAX_NESTING_DEPTH));
}

#[test]
fn depth_scanner_is_conservative_on_malformed_input() {
    // The decoder owns byte-level errors; the scanner must not reject a
    // payload it cannot parse except for depth.
    let truncated: [(&str, Vec<u8>); 5] = [
        ("array32 header without length", vec![0xdd]),
        (
            "str16 past end of payload",
            vec![0xda, 0xff, 0xff, 0x91, 0x91],
        ),
        ("bin8 past end of payload", vec![0xc4, 0x10, 0x00]),
        ("ext32 truncated", vec![0xc9, 0x00, 0x00, 0x10, 0x00]),
        ("fixext16 truncated", vec![0xd8, 0x00]),
    ];
    for (name, wire) in truncated {
        assert!(
            msgpack_depth_within(&wire, MSGPACK_MAX_NESTING_DEPTH),
            "{name} must be left to the decoder"
        );
    }
    // Depth is still judged when every length prefix is readable: a
    // truncated chain of limit+1 markers refuses at the last push.
    assert!(!msgpack_depth_within(
        &chain(MSGPACK_MAX_NESTING_DEPTH + 1)[..MSGPACK_MAX_NESTING_DEPTH + 1],
        MSGPACK_MAX_NESTING_DEPTH
    ));
}

#[test]
fn scan_reports_the_end_of_one_complete_value() {
    let named = rmp_serde::to_vec_named(&serde_json::json!({
        "nested": [1, 2.5, "text", true, null, {"k": [3]}],
    }))
    .expect("encode MessagePack map");
    let wires: [(&str, Vec<u8>, usize); 16] = [
        ("nil", vec![0xc0], 1),
        ("positive fixint", vec![0x79], 1),
        ("negative fixint", vec![0xff], 1),
        ("empty array", vec![0x90], 1),
        ("empty map", vec![0x80], 1),
        ("nested arrays", vec![0x92, 0x90, 0x91, 0xc0], 4),
        ("array16", vec![0xdc, 0x00, 0x02, 0x01, 0x02], 5),
        ("map16", vec![0xde, 0x00, 0x01, 0xa1, b'k', 0x01], 6),
        ("fixstr", vec![0xa1, b'a'], 2),
        ("str8", vec![0xd9, 0x01, b'a'], 3),
        ("bin8", vec![0xc4, 0x02, 0x00, 0x01], 4),
        ("fixext1", vec![0xd4, 0x00, 0xff], 3),
        ("ext8", vec![0xc7, 0x01, 0x00, 0xff], 4),
        ("float64", vec![0xcb, 0, 0, 0, 0, 0, 0, 0, 0], 9),
        ("uint8", vec![0xcc, 0x01], 2),
        ("named MessagePack map", named.clone(), named.len()),
    ];
    for (name, wire, expected_end) in wires {
        let scan = msgpack_scan(&wire, MSGPACK_MAX_NESTING_DEPTH);
        assert!(scan.within_depth, "{name}: within depth");
        assert_eq!(
            scan.first_value_end,
            Some(expected_end),
            "{name}: value end"
        );
        assert!(
            !scan.has_trailing_bytes(wire.len()),
            "{name}: no trailing bytes"
        );

        let mut trailing = wire.clone();
        trailing.push(0x79);
        let scan = msgpack_scan(&trailing, MSGPACK_MAX_NESTING_DEPTH);
        assert_eq!(
            scan.first_value_end,
            Some(expected_end),
            "{name}: end stays before trailing bytes"
        );
        assert!(
            scan.has_trailing_bytes(trailing.len()),
            "{name}: trailing byte is detected"
        );

        let mut truncated_tail = wire.clone();
        truncated_tail.push(0x91);
        let scan = msgpack_scan(&truncated_tail, MSGPACK_MAX_NESTING_DEPTH);
        assert!(
            scan.has_trailing_bytes(truncated_tail.len()),
            "{name}: trailing truncated value still counts as trailing bytes"
        );
    }
}

#[test]
fn scan_has_no_value_end_for_empty_or_malformed_input() {
    let malformed: [(&str, Vec<u8>); 7] = [
        ("empty", Vec::new()),
        ("truncated array", vec![0x91]),
        ("truncated map entry", vec![0x81, 0xa1, b'k']),
        ("truncated string", vec![0xa2, b'a']),
        ("truncated bin", vec![0xc4, 0x02, 0x00]),
        ("truncated ext", vec![0xc7, 0x02, 0x00, 0x00]),
        ("truncated float", vec![0xca, 0x00]),
    ];
    for (name, wire) in malformed {
        let scan = msgpack_scan(&wire, MSGPACK_MAX_NESTING_DEPTH);
        assert!(scan.within_depth, "{name}: malformed input is not deep");
        assert_eq!(scan.first_value_end, None, "{name}: no complete value");
        assert!(!scan.has_trailing_bytes(wire.len()), "{name}");
    }
}

/// A canonical five-field envelope: bin-marked 16-byte UUID, string
/// encoding token, bin payload, positive u64 seq, positive u32 epoch.
fn canonical(seq: u64, epoch: u32) -> Vec<u8> {
    let mut wire = Vec::new();
    write_map_len(&mut wire, 5).unwrap();
    write_str(&mut wire, "from_player").unwrap();
    write_bin(&mut wire, &[0x11; 16]).unwrap();
    write_str(&mut wire, "encoding").unwrap();
    write_str(&mut wire, "rkyv").unwrap();
    write_str(&mut wire, "payload").unwrap();
    write_bin(&mut wire, &[1, 2, 3]).unwrap();
    write_str(&mut wire, "seq").unwrap();
    write_uint(&mut wire, seq).unwrap();
    write_str(&mut wire, "epoch").unwrap();
    write_u32(&mut wire, epoch).unwrap();
    wire
}

fn assert_rejected(wire: &[u8], expected_phrase: &str) {
    let error = match decode_v3_binary_game_data(wire) {
        Ok(frame) => panic!("envelope must be rejected, decoded: {frame:?}"),
        Err(error) => error,
    };
    assert!(
        error.contains(expected_phrase),
        "expected error containing {expected_phrase:?}, got: {error}"
    );
    assert!(
        error.starts_with("v3 binary GameData"),
        "every rejection must carry the envelope prefix, got: {error}"
    );
}

#[test]
fn accepts_a_canonical_envelope() {
    let frame = decode_v3_binary_game_data(&canonical(7, 3)).expect("canonical decodes");
    assert_eq!(frame.from_player, PlayerId::from_bytes([0x11; 16]));
    assert_eq!(frame.encoding, GameDataEncoding::Rkyv);
    assert_eq!(frame.payload, vec![1, 2, 3]);
    assert_eq!(frame.seq, 7);
    assert_eq!(frame.epoch, 3);
}

#[test]
fn accepts_the_boundary_delivery_stamps() {
    let frame = decode_v3_binary_game_data(&canonical(u64::MAX, u32::MAX))
        .expect("u64::MAX/u32::MAX stamps decode");
    assert_eq!(frame.seq, u64::MAX);
    assert_eq!(frame.epoch, u32::MAX);
}

#[test]
fn rejects_a_non_map_envelope() {
    let mut wire = Vec::new();
    write_uint(&mut wire, 1).unwrap();
    assert_rejected(&wire, "is not a map");
}

#[test]
fn rejects_duplicate_fields() {
    // A six-field map whose `seq` appears twice: the second occurrence must
    // be refused before its value is even read.
    let mut wire = Vec::new();
    write_map_len(&mut wire, 6).unwrap();
    write_str(&mut wire, "seq").unwrap();
    write_uint(&mut wire, 7).unwrap();
    write_str(&mut wire, "seq").unwrap();
    write_uint(&mut wire, 9).unwrap();
    write_str(&mut wire, "epoch").unwrap();
    write_u32(&mut wire, 3).unwrap();
    write_str(&mut wire, "from_player").unwrap();
    write_bin(&mut wire, &[0x11; 16]).unwrap();
    write_str(&mut wire, "encoding").unwrap();
    write_str(&mut wire, "rkyv").unwrap();
    write_str(&mut wire, "payload").unwrap();
    write_bin(&mut wire, &[1, 2, 3]).unwrap();
    assert_rejected(&wire, "duplicate field");
}

#[test]
fn rejects_unknown_fields() {
    let mut wire = Vec::new();
    write_map_len(&mut wire, 1).unwrap();
    write_str(&mut wire, "bogus").unwrap();
    write_uint(&mut wire, 1).unwrap();
    assert_rejected(&wire, "unknown field");
}

#[test]
fn rejects_missing_fields() {
    let mut wire = Vec::new();
    write_map_len(&mut wire, 0).unwrap();
    assert_rejected(&wire, "missing field \"from_player\"");

    // One field alone is still incomplete.
    let mut wire = Vec::new();
    write_map_len(&mut wire, 1).unwrap();
    write_str(&mut wire, "from_player").unwrap();
    write_bin(&mut wire, &[0x11; 16]).unwrap();
    assert_rejected(&wire, "missing field");
}

#[test]
fn rejects_zero_delivery_stamps() {
    assert_rejected(&canonical(0, 3), "seq must be non-zero");
    assert_rejected(&canonical(7, 0), "epoch must be non-zero");
}

#[test]
fn rejects_a_non_uuid_from_player() {
    let mut wire = Vec::new();
    write_map_len(&mut wire, 1).unwrap();
    write_str(&mut wire, "from_player").unwrap();
    write_bin(&mut wire, &[0x11; 15]).unwrap();
    assert_rejected(&wire, "16-byte binary UUID");

    // A string-marked value is not a binary UUID either.
    let mut wire = Vec::new();
    write_map_len(&mut wire, 1).unwrap();
    write_str(&mut wire, "from_player").unwrap();
    write_str(&mut wire, "0123456789abcdef").unwrap();
    assert_rejected(&wire, "from_player is not binary data");
}

#[test]
fn rejects_trailing_bytes() {
    let mut wire = canonical(7, 3);
    wire.push(0x01);
    assert_rejected(&wire, "trailing bytes");
}

#[test]
fn rejects_a_truncated_payload() {
    let mut wire = Vec::new();
    write_map_len(&mut wire, 1).unwrap();
    write_str(&mut wire, "payload").unwrap();
    write_bin_len(&mut wire, 10).unwrap();
    wire.extend_from_slice(&[1, 2]);
    assert_rejected(&wire, "is truncated");
}

#[test]
fn rejects_unknown_encoding_tokens() {
    let mut wire = Vec::new();
    write_map_len(&mut wire, 1).unwrap();
    write_str(&mut wire, "encoding").unwrap();
    write_str(&mut wire, "bson").unwrap();
    assert_rejected(&wire, "unknown token");
}

/// Issue #627: `protobuf` joined `rkyv` as a declared opaque encoding
/// token, so the strict decoder must accept it end to end.
#[test]
fn accepts_every_declared_encoding_token() {
    for (token, expected) in [
        ("json", GameDataEncoding::Json),
        ("message_pack", GameDataEncoding::MessagePack),
        ("rkyv", GameDataEncoding::Rkyv),
        ("protobuf", GameDataEncoding::Protobuf),
    ] {
        let mut wire = Vec::new();
        write_map_len(&mut wire, 5).unwrap();
        write_str(&mut wire, "from_player").unwrap();
        write_bin(&mut wire, &[0x11; 16]).unwrap();
        write_str(&mut wire, "encoding").unwrap();
        write_str(&mut wire, token).unwrap();
        write_str(&mut wire, "payload").unwrap();
        write_bin(&mut wire, &[9]).unwrap();
        write_str(&mut wire, "seq").unwrap();
        write_uint(&mut wire, 1).unwrap();
        write_str(&mut wire, "epoch").unwrap();
        write_u32(&mut wire, 1).unwrap();

        let frame = decode_v3_binary_game_data(&wire)
            .unwrap_or_else(|error| panic!("{token} must decode: {error}"));
        assert_eq!(frame.encoding, expected, "token {token} maps exactly");
    }
}

#[test]
fn rejects_non_string_keys() {
    let mut wire = Vec::new();
    write_map_len(&mut wire, 1).unwrap();
    write_uint(&mut wire, 1).unwrap();
    write_uint(&mut wire, 1).unwrap();
    assert_rejected(&wire, "envelope key is not a string");
}

#[test]
fn rejects_non_integer_delivery_stamps() {
    let mut wire = Vec::new();
    write_map_len(&mut wire, 1).unwrap();
    write_str(&mut wire, "seq").unwrap();
    write_str(&mut wire, "7").unwrap();
    assert_rejected(&wire, "seq is not a u64 integer");

    let mut wire = Vec::new();
    write_map_len(&mut wire, 1).unwrap();
    write_str(&mut wire, "epoch").unwrap();
    write_str(&mut wire, "3").unwrap();
    assert_rejected(&wire, "epoch is not a u32 integer");
}

#[test]
fn rejects_out_of_range_integer_delivery_stamps() {
    // A narrowing `as`-cast regression would silently wrap these; the
    // decoder must refuse them instead.
    let mut wire = Vec::new();
    write_map_len(&mut wire, 1).unwrap();
    write_str(&mut wire, "epoch").unwrap();
    write_uint(&mut wire, u64::from(u32::MAX) + 1).unwrap();
    assert_rejected(&wire, "epoch is not a u32 integer");

    let mut wire = Vec::new();
    write_map_len(&mut wire, 1).unwrap();
    write_str(&mut wire, "seq").unwrap();
    write_sint(&mut wire, -1).unwrap();
    assert_rejected(&wire, "seq is not a u64 integer");
}

#[test]
fn rejects_non_string_encoding_values() {
    let mut wire = Vec::new();
    write_map_len(&mut wire, 1).unwrap();
    write_str(&mut wire, "encoding").unwrap();
    write_uint(&mut wire, 1).unwrap();
    assert_rejected(&wire, "encoding is not a string");
}

#[test]
fn rejects_non_binary_payload_values() {
    let mut wire = Vec::new();
    write_map_len(&mut wire, 1).unwrap();
    write_str(&mut wire, "payload").unwrap();
    write_str(&mut wire, "bytes").unwrap();
    assert_rejected(&wire, "payload is not binary data");
}

#[test]
fn accepts_an_empty_payload() {
    // The encoder pins zero-length payloads at the bin8 boundary
    // (sending.rs `bin_boundaries`), so the decoder must keep accepting
    // them.
    let mut wire = Vec::new();
    write_map_len(&mut wire, 5).unwrap();
    write_str(&mut wire, "from_player").unwrap();
    write_bin(&mut wire, &[0x11; 16]).unwrap();
    write_str(&mut wire, "encoding").unwrap();
    write_str(&mut wire, "json").unwrap();
    write_str(&mut wire, "payload").unwrap();
    write_bin(&mut wire, &[]).unwrap();
    write_str(&mut wire, "seq").unwrap();
    write_uint(&mut wire, 1).unwrap();
    write_str(&mut wire, "epoch").unwrap();
    write_u32(&mut wire, 1).unwrap();

    let frame = decode_v3_binary_game_data(&wire).expect("empty payload decodes");
    assert!(frame.payload.is_empty());
    assert_eq!(frame.encoding, GameDataEncoding::Json);
}

#[test]
fn bounded_message_pack_decode_enforces_depth_trailing_and_truncation() {
    let limit = usize::from(PAYLOAD_MAX_DEPTH);
    let chain = |levels: usize| {
        let mut wire = vec![0x91u8; levels];
        wire.push(0xc0);
        wire
    };

    let at_limit = decode_message_pack_relay_value(&chain(limit), limit)
        .expect("depth boundary payload decodes");
    let expected = (0..limit).fold(serde_json::Value::Null, |value, _| {
        serde_json::Value::Array(vec![value])
    });
    assert_eq!(at_limit, expected);

    assert!(matches!(
        decode_message_pack_relay_value(&chain(limit + 1), limit),
        Err(MessagePackPayloadError::NestingTooDeep { max_depth }) if max_depth == limit
    ));

    let mut trailing =
        rmp_serde::to_vec_named(&serde_json::json!({"x": 1})).expect("encode MessagePack fixture");
    trailing.push(0x79);
    assert!(matches!(
        decode_message_pack_relay_value(&trailing, limit),
        Err(MessagePackPayloadError::TrailingBytes)
    ));

    assert!(matches!(
        decode_message_pack_relay_value(&[0x91], limit),
        Err(MessagePackPayloadError::Decode(_))
    ));
    assert!(matches!(
        decode_message_pack_relay_value(&[], limit),
        Err(MessagePackPayloadError::Decode(_))
    ));
}

#[test]
fn bounded_json_relay_decode_enforces_depth_trailing_and_private_keys() {
    let limit = usize::from(PAYLOAD_MAX_DEPTH);
    let chain =
        |levels: usize| format!("{}null{}", "[".repeat(levels), "]".repeat(levels)).into_bytes();

    let at_limit = decode_json_relay_value(&chain(limit), limit).expect("boundary JSON decodes");
    assert!(at_limit.is_array());
    assert!(matches!(
        decode_json_relay_value(&chain(limit + 1), limit),
        Err(JsonPayloadError::NestingTooDeep { max_depth }) if max_depth == limit
    ));
    assert!(matches!(
        decode_json_relay_value(br#"{"x":1} null"#, limit),
        Err(JsonPayloadError::Decode(_))
    ));
    assert!(matches!(
        decode_json_relay_value(br#"{"x":"#, limit),
        Err(JsonPayloadError::Decode(_))
    ));
    let private_key = br#"{"$serde_json::private::RawValue":"[1]"}"#;
    let error = decode_json_relay_value(private_key, limit)
        .expect_err("serde_json private key must refuse");
    assert!(
        error.to_string().contains("serde_json private key"),
        "{error}"
    );
    assert_eq!(
        decode_json_relay_value(br#"{"x":1}"#, limit).expect("ordinary object decodes"),
        serde_json::json!({"x": 1})
    );
}

proptest! {
    #[test]
    #[cfg_attr(miri, ignore)]
    fn bounded_message_pack_decode_never_breaks_the_depth_or_trailing_boundary(
        payload in proptest::collection::vec(any::<u8>(), 0..256)
    ) {
        let limit = usize::from(PAYLOAD_MAX_DEPTH);
        let scan = msgpack_scan(&payload, limit);
        let result = decode_message_pack_relay_value(&payload, limit);
        if result.is_ok() {
            prop_assert!(scan.within_depth);
            prop_assert!(!scan.has_trailing_bytes(payload.len()));
        }
        if !scan.within_depth {
            let over_depth = matches!(
                result,
                Err(MessagePackPayloadError::NestingTooDeep { max_depth }) if max_depth == limit
            );
            prop_assert!(over_depth);
        } else if scan.has_trailing_bytes(payload.len()) {
            let trailing = matches!(result, Err(MessagePackPayloadError::TrailingBytes));
            prop_assert!(trailing);
        }
    }
}
