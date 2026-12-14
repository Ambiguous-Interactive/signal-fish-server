#![no_main]
//! Coverage-guided fuzzing of the compact game-data codec (#2049, draft).
//!
//! Feed an arbitrary byte slice to both compact decoders
//! (`decode_compact_server_frame` and `decode_compact_client_frame`). Each
//! decode must return `Ok`/`Err` without a panic. A frame that decodes must
//! re-encode to exactly the input bytes: the codec gives each frame one wire
//! form, so SDK goldens cannot drift. A mismatch is a panic, so libFuzzer
//! reports it.
use libfuzzer_sys::fuzz_target;
use signal_fish_server::protocol::compact::{
    decode_compact_client_frame, decode_compact_server_frame, encode_compact_client_frame,
    encode_compact_server_frame,
};

fuzz_target!(|data: &[u8]| {
    if let Ok(frame) = decode_compact_server_frame(data) {
        let mut wire = Vec::new();
        assert!(
            encode_compact_server_frame(&frame, &mut wire).is_ok(),
            "a decoded server frame must re-encode: {frame:?}"
        );
        assert_eq!(wire, data, "server frame has a second wire form: {frame:?}");
        assert_eq!(frame.encoded_len(), data.len());
    }
    if let Ok(frame) = decode_compact_client_frame(data) {
        let mut wire = Vec::new();
        assert!(
            encode_compact_client_frame(&frame, &mut wire).is_ok(),
            "a decoded client frame must re-encode: {frame:?}"
        );
        assert_eq!(wire, data, "client frame has a second wire form: {frame:?}");
        assert_eq!(frame.encoded_len(), data.len());
    }
});
