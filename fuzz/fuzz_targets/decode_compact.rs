#![no_main]
//! Coverage-guided fuzzing of the compact game-data codec (#2049) and its
//! codec section (#2057).
//!
//! Feed an arbitrary byte slice to both compact decoders
//! (`decode_compact_server_frame` and `decode_compact_client_frame`). Each
//! decode must return `Ok`/`Err` without a panic. A frame that decodes must
//! re-encode to exactly the input bytes: the codec gives each frame one wire
//! form, so SDK goldens cannot drift. A mismatch is a panic, so libFuzzer
//! reports it.
//!
//! For the codec section, a decoded frame must also obey these rules:
//! - It has a codec section exactly when header bit 7 (X) is set.
//! - Only a stateful codec resets, and a stateful codec is used only on a
//!   reliable broadcast frame.
//! - The stream barrier admits a recipient index at or below the reset
//!   basis and nothing above it. A stateless codec admits every recipient.
use libfuzzer_sys::fuzz_target;
use signal_fish_server::protocol::compact::{
    compact_header_has_codec, decode_compact_client_frame, decode_compact_server_frame,
    encode_compact_client_frame, encode_compact_server_frame, CompactClientFrame,
    CompactCodecRelay, CompactCodecSection, CompactDelivery, CompactServerFrame,
};

/// Check the codec section rules of one decoded frame.
fn check_codec(
    data: &[u8],
    codec: Option<CompactCodecSection>,
    reliable_broadcast: bool,
    side: &str,
) {
    assert_eq!(
        codec.is_some(),
        compact_header_has_codec(data),
        "{side} frame: codec section and X bit differ: {codec:?}"
    );
    let Some(section) = codec else {
        return;
    };
    if section.is_reset() {
        assert!(
            section.codec.is_stateful(),
            "{side} frame resets a stateless codec: {section:?}"
        );
    }
    if section.codec.is_stateful() {
        assert!(
            reliable_broadcast,
            "{side} frame uses a stateful codec off a reliable broadcast: {section:?}"
        );
    }
    let relay = CompactCodecRelay {
        section,
        stream_basis: section.reset_basis,
    };
    match section.reset_basis {
        Some(basis) => {
            assert!(relay.barrier_admits(Some(basis)));
            assert!(relay.barrier_admits(Some(0)));
            if let Some(above) = basis.checked_add(1) {
                assert!(!relay.barrier_admits(Some(above)));
            }
            assert!(!relay.barrier_admits(None));
        }
        None if !section.codec.is_stateful() => {
            assert!(relay.barrier_admits(None));
            assert!(relay.barrier_admits(Some(u32::MAX)));
        }
        None => {
            // A follow-on frame without a stream admits no recipient.
            assert!(!relay.barrier_admits(Some(0)));
        }
    }
}

fuzz_target!(|data: &[u8]| {
    if let Ok(frame) = decode_compact_server_frame(data) {
        let mut wire = Vec::new();
        assert!(
            encode_compact_server_frame(&frame, &mut wire).is_ok(),
            "a decoded server frame must re-encode: {frame:?}"
        );
        assert_eq!(wire, data, "server frame has a second wire form: {frame:?}");
        assert_eq!(frame.encoded_len(), data.len());
        let reliable_broadcast = matches!(
            frame,
            CompactServerFrame::Broadcast {
                delivery: CompactDelivery::Reliable,
                ..
            }
        );
        check_codec(data, frame.codec(), reliable_broadcast, "server");
    }
    if let Ok(frame) = decode_compact_client_frame(data) {
        let mut wire = Vec::new();
        assert!(
            encode_compact_client_frame(&frame, &mut wire).is_ok(),
            "a decoded client frame must re-encode: {frame:?}"
        );
        assert_eq!(wire, data, "client frame has a second wire form: {frame:?}");
        assert_eq!(frame.encoded_len(), data.len());
        let reliable_broadcast = matches!(
            frame,
            CompactClientFrame::Broadcast {
                delivery: CompactDelivery::Reliable,
                ..
            }
        );
        check_codec(data, frame.codec(), reliable_broadcast, "client");
    }
});
