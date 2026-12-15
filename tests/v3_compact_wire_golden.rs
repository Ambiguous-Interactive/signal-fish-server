//! GOLDEN COMPACT GAME-DATA FRAMES (#2049): these lock the byte layout
//! of the `compact_game_data` codec in `signal_fish_server::protocol::compact`.
//!
//! The server offers the capability behind `protocol.enable_compact_game_data`.
//! These goldens are the reference for the server and for the Rust, .NET and Godot SDK
//! decoders, so each one is an exact hex string, not a round trip only.
//!
//! Header byte: `X(1) kind(3) enc(2) class(2)`, most significant bit first.
//! Varints are unsigned LEB128 in their shortest form.

use proptest::prelude::*;
use signal_fish_server::protocol::compact::{
    decode_compact_client_frame, decode_compact_server_frame, encode_compact_client_frame,
    encode_compact_server_frame, CompactClientFrame, CompactDelivery, CompactField,
    CompactFrameError, CompactServerFrame, COMPACT_CLIENT_ENVELOPE_MAX_LEN,
    COMPACT_SERVER_ENVELOPE_MAX_LEN,
};
use signal_fish_server::protocol::{
    DeliveryClass, GameDataEncoding, ADDRESSED_BINARY_GAME_DATA_CAPABILITY,
    COMPACT_GAME_DATA_CAPABILITY,
};
use signal_fish_server::security::token_binding::{
    compact_token_binding_tag, verify_compact_token_binding_tag, TokenBindingError,
    TOKEN_BINDING_COMPACT_DOMAIN, TOKEN_BINDING_COMPACT_TAG_LEN,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    assert!(digits.len().is_multiple_of(2), "odd hex length in {text:?}");
    digits
        .chunks(2)
        .map(|pair| {
            let pair = std::str::from_utf8(pair).expect("ascii hex");
            u8::from_str_radix(pair, 16).expect("hex digit pair")
        })
        .collect()
}

fn server_bytes(frame: &CompactServerFrame<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    encode_compact_server_frame(frame, &mut out).expect("server frame encodes");
    assert_eq!(
        out.len(),
        frame.encoded_len(),
        "encoded_len matches the bytes"
    );
    out
}

fn client_bytes(frame: &CompactClientFrame<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    encode_compact_client_frame(frame, &mut out).expect("client frame encodes");
    assert_eq!(
        out.len(),
        frame.encoded_len(),
        "encoded_len matches the bytes"
    );
    out
}

/// Encode, compare with the golden hex, decode, and compare with the frame.
fn assert_server_golden(frame: CompactServerFrame<'_>, golden: &str) {
    let wire = server_bytes(&frame);
    assert_eq!(hex(&wire), golden.replace(' ', ""), "server golden drift");
    let decoded = decode_compact_server_frame(&wire).expect("server golden decodes");
    assert_eq!(decoded, frame, "server golden decodes to the same frame");
}

fn assert_client_golden(frame: CompactClientFrame<'_>, golden: &str) {
    let wire = client_bytes(&frame);
    assert_eq!(hex(&wire), golden.replace(' ', ""), "client golden drift");
    let decoded = decode_compact_client_frame(&wire).expect("client golden decodes");
    assert_eq!(decoded, frame, "client golden decodes to the same frame");
}

fn server_refusal(wire: &[u8]) -> CompactFrameError {
    match decode_compact_server_frame(wire) {
        Ok(frame) => panic!("server frame {} must be refused, got {frame:?}", hex(wire)),
        Err(error) => error,
    }
}

fn client_refusal(wire: &[u8]) -> CompactFrameError {
    match decode_compact_client_frame(wire) {
        Ok(frame) => panic!("client frame {} must be refused, got {frame:?}", hex(wire)),
        Err(error) => error,
    }
}

const PAYLOAD_JSON: &[u8] = br#"{"x":1}"#;
/// MessagePack `{"x":1}`.
const PAYLOAD_MSGPACK: &[u8] = &[0x81, 0xa1, 0x78, 0x01];

/// The 256 B JSON payload of the design's red-test maximum:
/// `{"p":"` + 248 `a` + `"}`.
fn max_json_payload() -> Vec<u8> {
    let mut payload = br#"{"p":""#.to_vec();
    payload.extend(std::iter::repeat_n(b'a', 248));
    payload.extend_from_slice(br#""}"#);
    assert_eq!(payload.len(), 256);
    payload
}

// ---------------------------------------------------------------------------
// Capability token
// ---------------------------------------------------------------------------

#[test]
fn capability_token_is_stable_and_distinct() {
    assert_eq!(COMPACT_GAME_DATA_CAPABILITY, "compact_game_data");
    assert_ne!(
        COMPACT_GAME_DATA_CAPABILITY,
        ADDRESSED_BINARY_GAME_DATA_CAPABILITY
    );
}

// ---------------------------------------------------------------------------
// Design §1 goldens: server -> client
// ---------------------------------------------------------------------------

#[test]
fn golden_server_reliable_json_broadcast() {
    // hdr 0x00 = X 0, kind 000, enc 00 json, class 00 reliable.
    assert_server_golden(
        CompactServerFrame::Broadcast {
            encoding: GameDataEncoding::Json,
            delivery: CompactDelivery::Reliable,
            sender_index: 3,
            seq: 43,
            payload: PAYLOAD_JSON,
        },
        "00 03 2b 7b 22 78 22 3a 31 7d",
    );
}

#[test]
fn golden_server_latest_message_pack_broadcast() {
    // hdr 0x05 = kind 000, enc 01 message_pack, class 01 latest.
    // index 130 = 82 01, seq 300 = ac 02, key 7 = 07: a 6 B envelope.
    let frame = CompactServerFrame::Broadcast {
        encoding: GameDataEncoding::MessagePack,
        delivery: CompactDelivery::Latest { key: 7 },
        sender_index: 130,
        seq: 300,
        payload: PAYLOAD_MSGPACK,
    };
    assert_server_golden(frame, "05 82 01 ac 02 07 81 a1 78 01");
    assert_eq!(frame.encoded_len() - PAYLOAD_MSGPACK.len(), 6);
}

#[test]
fn golden_server_red_test_maximum_is_262_bytes() {
    // hdr 0x01 = latest JSON; index 127 = 7f; seq 2,097,151 = ff ff 7f;
    // key 127 = 7f; then the 256 B payload.
    let payload = max_json_payload();
    let frame = CompactServerFrame::Broadcast {
        encoding: GameDataEncoding::Json,
        delivery: CompactDelivery::Latest { key: 127 },
        sender_index: 127,
        seq: 2_097_151,
        payload: &payload,
    };
    let wire = server_bytes(&frame);
    assert_eq!(wire.len(), 262);
    assert_eq!(hex(wire.get(..6).expect("envelope")), "017fffff7f7f");
    assert_eq!(wire.get(6..), Some(payload.as_slice()));
    let decoded = decode_compact_server_frame(&wire).expect("maximum decodes");
    assert_eq!(decoded, frame);
}

#[test]
fn golden_server_volatile_and_opaque_encodings() {
    // hdr 0x0a = enc 10 rkyv, class 10 volatile; hdr 0x0e = enc 11 protobuf.
    assert_server_golden(
        CompactServerFrame::Broadcast {
            encoding: GameDataEncoding::Rkyv,
            delivery: CompactDelivery::Volatile,
            sender_index: 0,
            seq: 1,
            payload: &[0xde, 0xad],
        },
        "0a 00 01 de ad",
    );
    assert_server_golden(
        CompactServerFrame::Broadcast {
            encoding: GameDataEncoding::Protobuf,
            delivery: CompactDelivery::Volatile,
            sender_index: 0,
            seq: 1,
            payload: &[0x08, 0x01],
        },
        "0e 00 01 08 01",
    );
}

#[test]
fn golden_server_addressed_message_pack() {
    // hdr 0x14 = kind 001 addressed, enc 01 message_pack, class 00.
    assert_server_golden(
        CompactServerFrame::Addressed {
            encoding: GameDataEncoding::MessagePack,
            sender_index: 3,
            receipt: 9,
            payload: PAYLOAD_MSGPACK,
        },
        "14 03 09 81 a1 78 01",
    );
}

#[test]
fn server_header_byte_matrix() {
    let encodings = [
        (GameDataEncoding::Json, 0b00),
        (GameDataEncoding::MessagePack, 0b01),
        (GameDataEncoding::Rkyv, 0b10),
        (GameDataEncoding::Protobuf, 0b11),
    ];
    let deliveries = [
        (CompactDelivery::Reliable, 0b00),
        (CompactDelivery::Latest { key: 0 }, 0b01),
        (CompactDelivery::Volatile, 0b10),
    ];
    for (encoding, enc_bits) in encodings {
        for (delivery, class_bits) in deliveries {
            let wire = server_bytes(&CompactServerFrame::Broadcast {
                encoding,
                delivery,
                sender_index: 0,
                seq: 1,
                payload: &[],
            });
            assert_eq!(wire.first(), Some(&((enc_bits << 2) | class_bits)));
        }
        let wire = server_bytes(&CompactServerFrame::Addressed {
            encoding,
            sender_index: 0,
            receipt: 1,
            payload: &[],
        });
        assert_eq!(wire.first(), Some(&(0b001_0000 | (enc_bits << 2))));
    }
}

#[test]
fn server_envelope_maximum_is_21_bytes() {
    let frame = CompactServerFrame::Broadcast {
        encoding: GameDataEncoding::Json,
        delivery: CompactDelivery::Latest { key: u32::MAX },
        sender_index: u32::MAX,
        seq: u64::MAX,
        payload: &[],
    };
    assert_eq!(COMPACT_SERVER_ENVELOPE_MAX_LEN, 21);
    assert_eq!(server_bytes(&frame).len(), COMPACT_SERVER_ENVELOPE_MAX_LEN);
    let addressed = CompactServerFrame::Addressed {
        encoding: GameDataEncoding::Json,
        sender_index: u32::MAX,
        receipt: u64::MAX,
        payload: &[],
    };
    assert!(server_bytes(&addressed).len() <= COMPACT_SERVER_ENVELOPE_MAX_LEN);
}

// ---------------------------------------------------------------------------
// Design §2 goldens: client -> server
// ---------------------------------------------------------------------------

#[test]
fn golden_client_reliable_json_broadcast() {
    assert_client_golden(
        CompactClientFrame::Broadcast {
            encoding: GameDataEncoding::Json,
            delivery: CompactDelivery::Reliable,
            payload: PAYLOAD_JSON,
        },
        "00 7b 22 78 22 3a 31 7d",
    );
}

#[test]
fn golden_client_latest_message_pack_broadcast() {
    assert_client_golden(
        CompactClientFrame::Broadcast {
            encoding: GameDataEncoding::MessagePack,
            delivery: CompactDelivery::Latest { key: 7 },
            payload: PAYLOAD_MSGPACK,
        },
        "05 07 81 a1 78 01",
    );
}

#[test]
fn golden_client_addressed_message_pack() {
    // hdr 0x14 = kind 001, enc 01, class 00; target index 130 = 82 01.
    assert_client_golden(
        CompactClientFrame::Addressed {
            encoding: GameDataEncoding::MessagePack,
            target_index: 130,
            payload: PAYLOAD_MSGPACK,
        },
        "14 82 01 81 a1 78 01",
    );
}

#[test]
fn client_envelope_maximum_is_6_bytes() {
    assert_eq!(COMPACT_CLIENT_ENVELOPE_MAX_LEN, 6);
    let latest = CompactClientFrame::Broadcast {
        encoding: GameDataEncoding::Json,
        delivery: CompactDelivery::Latest { key: u32::MAX },
        payload: &[],
    };
    let addressed = CompactClientFrame::Addressed {
        encoding: GameDataEncoding::Json,
        target_index: u32::MAX,
        payload: &[],
    };
    assert_eq!(client_bytes(&latest).len(), COMPACT_CLIENT_ENVELOPE_MAX_LEN);
    assert_eq!(
        client_bytes(&addressed).len(),
        COMPACT_CLIENT_ENVELOPE_MAX_LEN
    );
}

#[test]
fn payload_is_borrowed_from_the_frame() {
    let wire = unhex("00 03 2b 7b 22 78 22 3a 31 7d");
    let frame = decode_compact_server_frame(&wire).expect("golden decodes");
    let payload = frame.payload();
    assert_eq!(payload, PAYLOAD_JSON);
    let tail = wire.get(3..).expect("payload range");
    assert!(std::ptr::eq(payload.as_ptr(), tail.as_ptr()));

    let wire = unhex("05 07 81 a1 78 01");
    let frame = decode_compact_client_frame(&wire).expect("golden decodes");
    let tail = wire.get(2..).expect("payload range");
    assert!(std::ptr::eq(frame.payload().as_ptr(), tail.as_ptr()));
}

#[test]
fn empty_payload_is_accepted() {
    // The codec treats the payload as opaque bytes; payload rules belong to
    // the server ingress, as for the v3 binary envelope.
    let frame = decode_compact_client_frame(&[0x00]).expect("header-only broadcast");
    assert_eq!(
        frame,
        CompactClientFrame::Broadcast {
            encoding: GameDataEncoding::Json,
            delivery: CompactDelivery::Reliable,
            payload: &[],
        }
    );
    let frame = decode_compact_server_frame(&[0x00, 0x00, 0x01]).expect("no payload");
    assert!(frame.payload().is_empty());
}

#[test]
fn delivery_maps_to_the_text_lane_class_and_key() {
    assert_eq!(CompactDelivery::Reliable.class(), DeliveryClass::Reliable);
    assert_eq!(CompactDelivery::Reliable.key(), None);
    assert_eq!(
        CompactDelivery::Latest { key: 9 }.class(),
        DeliveryClass::Latest
    );
    assert_eq!(CompactDelivery::Latest { key: 9 }.key(), Some(9));
    assert_eq!(CompactDelivery::Volatile.class(), DeliveryClass::Volatile);
    assert_eq!(CompactDelivery::Volatile.key(), None);

    // The text-lane rule: latest needs a key; reliable and volatile forbid one.
    assert_eq!(
        CompactDelivery::from_class_and_key(None, None),
        Some(CompactDelivery::Reliable)
    );
    assert_eq!(
        CompactDelivery::from_class_and_key(Some(DeliveryClass::Latest), Some(4)),
        Some(CompactDelivery::Latest { key: 4 })
    );
    assert_eq!(
        CompactDelivery::from_class_and_key(Some(DeliveryClass::Volatile), None),
        Some(CompactDelivery::Volatile)
    );
    assert_eq!(
        CompactDelivery::from_class_and_key(Some(DeliveryClass::Latest), None),
        None
    );
    assert_eq!(
        CompactDelivery::from_class_and_key(Some(DeliveryClass::Reliable), Some(1)),
        None
    );
    assert_eq!(CompactDelivery::from_class_and_key(None, Some(1)), None);
}

// ---------------------------------------------------------------------------
// Varint boundaries
// ---------------------------------------------------------------------------

const U32_BOUNDARIES: &[(u32, &str)] = &[
    (0, "00"),
    (127, "7f"),
    (128, "80 01"),
    (16_383, "ff 7f"),
    (16_384, "80 80 01"),
    (2_097_151, "ff ff 7f"),
    (2_097_152, "80 80 80 01"),
    (u32::MAX, "ff ff ff ff 0f"),
];

#[test]
fn sender_index_varint_boundaries_round_trip() {
    for &(index, varint) in U32_BOUNDARIES {
        let frame = CompactServerFrame::Broadcast {
            encoding: GameDataEncoding::Json,
            delivery: CompactDelivery::Reliable,
            sender_index: index,
            seq: 1,
            payload: &[],
        };
        assert_server_golden(frame, &format!("00 {varint} 01"));
    }
}

#[test]
fn key_and_target_index_varint_boundaries_round_trip() {
    for &(value, varint) in U32_BOUNDARIES {
        assert_client_golden(
            CompactClientFrame::Broadcast {
                encoding: GameDataEncoding::Json,
                delivery: CompactDelivery::Latest { key: value },
                payload: &[],
            },
            &format!("01 {varint}"),
        );
        assert_client_golden(
            CompactClientFrame::Addressed {
                encoding: GameDataEncoding::Json,
                target_index: value,
                payload: &[],
            },
            &format!("10 {varint}"),
        );
    }
}

#[test]
fn seq_and_receipt_varint_boundaries_round_trip() {
    let boundaries: &[(u64, &str)] = &[
        (1, "01"),
        (127, "7f"),
        (128, "80 01"),
        (16_383, "ff 7f"),
        (16_384, "80 80 01"),
        (2_097_151, "ff ff 7f"),
        (2_097_152, "80 80 80 01"),
        (u64::from(u32::MAX), "ff ff ff ff 0f"),
        (u64::MAX, "ff ff ff ff ff ff ff ff ff 01"),
    ];
    for &(seq, varint) in boundaries {
        assert_server_golden(
            CompactServerFrame::Broadcast {
                encoding: GameDataEncoding::Json,
                delivery: CompactDelivery::Reliable,
                sender_index: 0,
                seq,
                payload: &[],
            },
            &format!("00 00 {varint}"),
        );
        assert_server_golden(
            CompactServerFrame::Addressed {
                encoding: GameDataEncoding::Json,
                sender_index: 0,
                receipt: seq,
                payload: &[],
            },
            &format!("10 00 {varint}"),
        );
    }
}

#[test]
fn non_minimal_varints_are_refused() {
    use CompactField::{Key, SenderIndex, Seq, TargetIndex};
    let server_cases: &[(&str, CompactField)] = &[
        ("00 80 00 01", SenderIndex),          // 0 in two bytes
        ("00 ff 00 01", SenderIndex),          // 127 in two bytes
        ("00 80 80 00 01", SenderIndex),       // 0 in three bytes
        ("00 80 80 80 80 00 01", SenderIndex), // 0 in five bytes
        ("00 03 81 00", Seq),                  // 1 in two bytes
        ("00 03 ac 82 00", Seq),               // 300 in three bytes
        ("01 03 2b 87 00", Key),               // 7 in two bytes
    ];
    for &(wire, field) in server_cases {
        assert_eq!(
            server_refusal(&unhex(wire)),
            CompactFrameError::NonMinimal(field),
            "{wire}"
        );
    }
    assert_eq!(
        client_refusal(&unhex("01 87 00")),
        CompactFrameError::NonMinimal(Key)
    );
    assert_eq!(
        client_refusal(&unhex("10 82 81 00")),
        CompactFrameError::NonMinimal(TargetIndex)
    );
}

#[test]
fn overlong_varints_are_refused() {
    use CompactField::{Key, Receipt, SenderIndex, Seq, TargetIndex};
    let server_cases: &[(&str, CompactField)] = &[
        // 2^32 does not fit a u32.
        ("00 80 80 80 80 10 01", SenderIndex),
        ("00 ff ff ff ff 1f 01", SenderIndex),
        // A sixth byte is never valid for a u32.
        ("00 80 80 80 80 81 01 01", SenderIndex),
        // 2^64 does not fit a u64.
        ("00 00 80 80 80 80 80 80 80 80 80 02", Seq),
        ("00 00 ff ff ff ff ff ff ff ff ff 7f", Seq),
        // An eleventh byte is never valid for a u64.
        ("00 00 80 80 80 80 80 80 80 80 80 81 01", Seq),
        ("10 00 ff ff ff ff ff ff ff ff ff 03", Receipt),
        ("01 00 01 80 80 80 80 10", Key),
    ];
    for &(wire, field) in server_cases {
        assert_eq!(
            server_refusal(&unhex(wire)),
            CompactFrameError::Overflow(field),
            "{wire}"
        );
    }
    assert_eq!(
        client_refusal(&unhex("01 ff ff ff ff 1f")),
        CompactFrameError::Overflow(Key)
    );
    assert_eq!(
        client_refusal(&unhex("10 80 80 80 80 10")),
        CompactFrameError::Overflow(TargetIndex)
    );
}

#[test]
fn truncated_varints_are_refused() {
    use CompactField::{Key, Receipt, SenderIndex, Seq, TargetIndex};
    let server_cases: &[(&str, CompactField)] = &[
        ("00 80", SenderIndex),
        ("00 ff ff ff ff", SenderIndex),
        ("00 03 ac", Seq),
        ("00 03 ff ff ff ff ff ff ff ff ff", Seq),
        ("01 03 2b 87", Key),
        ("10 03 89", Receipt),
    ];
    for &(wire, field) in server_cases {
        assert_eq!(
            server_refusal(&unhex(wire)),
            CompactFrameError::Truncated(field),
            "{wire}"
        );
    }
    assert_eq!(
        client_refusal(&unhex("01 80")),
        CompactFrameError::Truncated(Key)
    );
    assert_eq!(
        client_refusal(&unhex("10 82")),
        CompactFrameError::Truncated(TargetIndex)
    );
}

#[test]
fn missing_fields_are_refused() {
    use CompactField::{Key, Receipt, SenderIndex, Seq, TargetIndex};
    let server_cases: &[(&str, CompactField)] = &[
        ("00", SenderIndex),
        ("00 03", Seq),
        ("01 03 2b", Key),
        ("10", SenderIndex),
        ("10 03", Receipt),
    ];
    for &(wire, field) in server_cases {
        assert_eq!(
            server_refusal(&unhex(wire)),
            CompactFrameError::Missing(field),
            "{wire}"
        );
    }
    // Latest without its key, and addressed without its target.
    assert_eq!(client_refusal(&[0x01]), CompactFrameError::Missing(Key));
    assert_eq!(client_refusal(&[0x05]), CompactFrameError::Missing(Key));
    assert_eq!(
        client_refusal(&[0x10]),
        CompactFrameError::Missing(TargetIndex)
    );
}

// ---------------------------------------------------------------------------
// Header and stamp refusals
// ---------------------------------------------------------------------------

#[test]
fn empty_frame_is_refused() {
    assert_eq!(server_refusal(&[]), CompactFrameError::Empty);
    assert_eq!(client_refusal(&[]), CompactFrameError::Empty);
}

#[test]
fn reserved_x_bit_is_refused() {
    for header in [0x80u8, 0x85, 0x90, 0xff] {
        assert_eq!(
            server_refusal(&[header, 0x03, 0x2b]),
            CompactFrameError::ReservedBit
        );
        assert_eq!(
            client_refusal(&[header, 0x07]),
            CompactFrameError::ReservedBit
        );
    }
}

#[test]
fn reserved_kinds_are_refused() {
    for kind in 0b010u8..=0b111 {
        let header = kind << 4;
        assert_eq!(
            server_refusal(&[header, 0x03, 0x2b]),
            CompactFrameError::ReservedKind(kind)
        );
        assert_eq!(
            client_refusal(&[header, 0x07]),
            CompactFrameError::ReservedKind(kind)
        );
    }
}

#[test]
fn class_11_is_refused() {
    for header in [0x03u8, 0x07, 0x0b, 0x0f, 0x13] {
        assert_eq!(
            server_refusal(&[header, 0x03, 0x2b]),
            CompactFrameError::ReservedClass
        );
        assert_eq!(
            client_refusal(&[header, 0x07]),
            CompactFrameError::ReservedClass
        );
    }
}

#[test]
fn addressed_frames_must_be_reliable() {
    // kind 001 with class 01 latest or 10 volatile.
    for header in [0x11u8, 0x12, 0x15, 0x1e] {
        assert_eq!(
            server_refusal(&[header, 0x03, 0x09]),
            CompactFrameError::AddressedNotReliable
        );
        assert_eq!(
            client_refusal(&[header, 0x02]),
            CompactFrameError::AddressedNotReliable
        );
    }
}

#[test]
fn zero_seq_and_receipt_are_refused() {
    assert_eq!(
        server_refusal(&unhex("00 03 00 7b 7d")),
        CompactFrameError::Zero(CompactField::Seq)
    );
    assert_eq!(
        server_refusal(&unhex("10 03 00 7b 7d")),
        CompactFrameError::Zero(CompactField::Receipt)
    );

    let mut out = Vec::new();
    let broadcast = CompactServerFrame::Broadcast {
        encoding: GameDataEncoding::Json,
        delivery: CompactDelivery::Reliable,
        sender_index: 3,
        seq: 0,
        payload: PAYLOAD_JSON,
    };
    assert_eq!(
        encode_compact_server_frame(&broadcast, &mut out),
        Err(CompactFrameError::Zero(CompactField::Seq))
    );
    let addressed = CompactServerFrame::Addressed {
        encoding: GameDataEncoding::Json,
        sender_index: 3,
        receipt: 0,
        payload: PAYLOAD_JSON,
    };
    assert_eq!(
        encode_compact_server_frame(&addressed, &mut out),
        Err(CompactFrameError::Zero(CompactField::Receipt))
    );
    assert!(out.is_empty(), "a refused encode writes nothing");
}

#[test]
fn encoders_append_to_the_buffer() {
    let mut out = vec![0xaa];
    encode_compact_client_frame(
        &CompactClientFrame::Broadcast {
            encoding: GameDataEncoding::Json,
            delivery: CompactDelivery::Reliable,
            payload: PAYLOAD_JSON,
        },
        &mut out,
    )
    .expect("client frame encodes");
    assert_eq!(hex(&out), "aa007b2278223a317d");
}

// ---------------------------------------------------------------------------
// Token binding v2 compact tag (design §5)
// ---------------------------------------------------------------------------

/// Fixed key: bytes 0x00..=0x1f.
fn tag_key() -> Vec<u8> {
    (0u8..32).collect()
}

/// Sequence 258 is `00 00 00 00 00 00 01 02` big-endian, so a byte-order
/// mistake changes the tag.
const TAG_SEQUENCE: u64 = 258;
const TAG_FINGERPRINT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn token_binding_compact_domain_is_stable() {
    assert_eq!(
        TOKEN_BINDING_COMPACT_DOMAIN,
        b"signalfish.tokenbinding.v2\0compact\0"
    );
    assert_eq!(TOKEN_BINDING_COMPACT_TAG_LEN, 16);
}

#[test]
fn golden_token_binding_compact_tag() {
    // Frame: the client latest MessagePack golden. Expected values are
    // HMAC-SHA-256(key, domain || u64be(258) || frame [|| fingerprint])[..16],
    // computed outside this crate (Python hmac/hashlib).
    let frame = unhex("05 07 81 a1 78 01");
    let key = tag_key();

    let tag = compact_token_binding_tag(&key, TAG_SEQUENCE, &frame, None).expect("tag");
    assert_eq!(hex(&tag), "1339c339d54633df2b33556f922719cf");

    let tag = compact_token_binding_tag(&key, TAG_SEQUENCE, &frame, Some(TAG_FINGERPRINT))
        .expect("fingerprint tag");
    assert_eq!(hex(&tag), "bd2ec0d008c1a7846ca60b2246928e55");
}

#[test]
fn token_binding_compact_tag_verifies_and_returns_the_frame() {
    let frame = unhex("05 07 81 a1 78 01");
    let key = tag_key();
    let mut tagged = frame.clone();
    tagged.extend_from_slice(&unhex("1339c339d54633df2b33556f922719cf"));

    let body = verify_compact_token_binding_tag(&key, TAG_SEQUENCE, &tagged, None)
        .expect("golden tag verifies");
    assert_eq!(body, frame.as_slice());
    assert_eq!(
        decode_compact_client_frame(body).expect("body decodes"),
        CompactClientFrame::Broadcast {
            encoding: GameDataEncoding::MessagePack,
            delivery: CompactDelivery::Latest { key: 7 },
            payload: PAYLOAD_MSGPACK,
        }
    );

    let mut fingerprinted = frame.clone();
    fingerprinted.extend_from_slice(&unhex("bd2ec0d008c1a7846ca60b2246928e55"));
    verify_compact_token_binding_tag(&key, TAG_SEQUENCE, &fingerprinted, Some(TAG_FINGERPRINT))
        .expect("fingerprint tag verifies");
}

#[test]
fn token_binding_compact_tag_rejects_any_change() {
    let key = tag_key();
    let mut tagged = unhex("05 07 81 a1 78 01");
    tagged.extend_from_slice(&unhex("1339c339d54633df2b33556f922719cf"));

    // One flipped bit anywhere: frame header, payload, or tag.
    for index in 0..tagged.len() {
        let mut flipped = tagged.clone();
        if let Some(byte) = flipped.get_mut(index) {
            *byte ^= 0x01;
        }
        assert!(
            matches!(
                verify_compact_token_binding_tag(&key, TAG_SEQUENCE, &flipped, None),
                Err(TokenBindingError::InvalidSignature)
            ),
            "bit flip at byte {index} must be rejected"
        );
    }

    // Another sequence, another key, or a missing or extra fingerprint.
    let reject = |result: Result<&[u8], TokenBindingError>| {
        assert!(matches!(result, Err(TokenBindingError::InvalidSignature)));
    };
    reject(verify_compact_token_binding_tag(
        &key,
        TAG_SEQUENCE + 1,
        &tagged,
        None,
    ));
    reject(verify_compact_token_binding_tag(
        &[0u8; 32],
        TAG_SEQUENCE,
        &tagged,
        None,
    ));
    reject(verify_compact_token_binding_tag(
        &key,
        TAG_SEQUENCE,
        &tagged,
        Some(TAG_FINGERPRINT),
    ));

    // A frame that cannot hold a tag, or that lost one byte of it.
    reject(verify_compact_token_binding_tag(
        &key,
        TAG_SEQUENCE,
        &[],
        None,
    ));
    reject(verify_compact_token_binding_tag(
        &key,
        TAG_SEQUENCE,
        &[0u8; TOKEN_BINDING_COMPACT_TAG_LEN - 1],
        None,
    ));
    let short = tagged.get(..tagged.len() - 1).expect("short frame");
    reject(verify_compact_token_binding_tag(
        &key,
        TAG_SEQUENCE,
        short,
        None,
    ));
}

// ---------------------------------------------------------------------------
// Round-trip properties
// ---------------------------------------------------------------------------

fn encoding_strategy() -> impl Strategy<Value = GameDataEncoding> {
    prop_oneof![
        Just(GameDataEncoding::Json),
        Just(GameDataEncoding::MessagePack),
        Just(GameDataEncoding::Rkyv),
        Just(GameDataEncoding::Protobuf),
    ]
}

fn delivery_strategy() -> impl Strategy<Value = CompactDelivery> {
    prop_oneof![
        Just(CompactDelivery::Reliable),
        any::<u32>().prop_map(|key| CompactDelivery::Latest { key }),
        Just(CompactDelivery::Volatile),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    #[cfg_attr(miri, ignore)]
    fn server_broadcast_round_trips(
        encoding in encoding_strategy(),
        delivery in delivery_strategy(),
        sender_index in any::<u32>(),
        seq in 1..=u64::MAX,
        payload in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        let frame = CompactServerFrame::Broadcast { encoding, delivery, sender_index, seq, payload: &payload };
        let wire = server_bytes(&frame);
        prop_assert_eq!(decode_compact_server_frame(&wire), Ok(frame));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn server_addressed_round_trips(
        encoding in encoding_strategy(),
        sender_index in any::<u32>(),
        receipt in 1..=u64::MAX,
        payload in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        let frame = CompactServerFrame::Addressed { encoding, sender_index, receipt, payload: &payload };
        let wire = server_bytes(&frame);
        prop_assert_eq!(decode_compact_server_frame(&wire), Ok(frame));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn client_frames_round_trip(
        encoding in encoding_strategy(),
        delivery in delivery_strategy(),
        target_index in any::<u32>(),
        addressed in any::<bool>(),
        payload in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        let frame = if addressed {
            CompactClientFrame::Addressed { encoding, target_index, payload: &payload }
        } else {
            CompactClientFrame::Broadcast { encoding, delivery, payload: &payload }
        };
        let wire = client_bytes(&frame);
        prop_assert_eq!(decode_compact_client_frame(&wire), Ok(frame));
    }

    /// Any byte string that decodes re-encodes to the same bytes: each frame
    /// has exactly one wire form.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn decoded_frames_have_one_wire_form(
        wire in proptest::collection::vec(any::<u8>(), 0..24),
    ) {
        if let Ok(frame) = decode_compact_server_frame(&wire) {
            prop_assert_eq!(server_bytes(&frame), wire.clone());
        }
        if let Ok(frame) = decode_compact_client_frame(&wire) {
            prop_assert_eq!(client_bytes(&frame), wire.clone());
        }
    }
}
