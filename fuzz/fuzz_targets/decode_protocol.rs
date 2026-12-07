#![no_main]
//! Coverage-guided fuzzing of the protocol decode surface.
//!
//! The libFuzzer counterpart to `assert_decoders_return` in
//! `tests/protocol_fuzz_hardening.rs`: feed an arbitrary byte slice to the one
//! production decode site (JSON text frame -> `ClientMessage`) plus the three
//! defense-in-depth / SDK-parity decoders (rmp -> `ClientMessage`, and both
//! encodings -> `ServerMessage`), and require that every decode returns
//! `Ok`/`Err` — never panics, aborts, or overflows the stack. A successful
//! parse must additionally survive re-serialization to both wire encodings.
//!
//! The property is the absence of a crash: libFuzzer treats any panic/abort as
//! a finding. Seed the corpus from `.llm/code-samples/protocol/*.jsonl` (see
//! fuzz/README.md). Run via the nightly `fuzz` CI job, never on stable.
//!
//! It also compares the fast relay parse (#1929) with the typed parse: when
//! the fast path takes a text frame, the typed parse must accept the frame
//! with the same meaning. A mismatch is a panic, so libFuzzer reports it.
use libfuzzer_sys::fuzz_target;
use serde_json::Value;
use signal_fish_server::protocol::raw_relay::{parse_raw_relay, RawRelayMessage};
use signal_fish_server::protocol::{ClientMessage, ServerMessage};

/// Panic unless the typed parse gives the meaning of a fast-path result.
fn check_fast_path(text: &str) {
    let Some(fast) = parse_raw_relay(text) else {
        return;
    };
    let typed = serde_json::from_str::<ClientMessage>(text);
    let payload = serde_json::from_str::<Value>(fast.payload().get());
    let same = match (&fast, &typed, &payload) {
        (
            RawRelayMessage::GameData { class, key, .. },
            Ok(ClientMessage::GameData {
                data,
                class: typed_class,
                key: typed_key,
            }),
            Ok(payload),
        ) => class == typed_class && key == typed_key && payload == data,
        (
            RawRelayMessage::Signal { to, generation, .. },
            Ok(ClientMessage::Signal {
                to: typed_to,
                generation: typed_generation,
                signal,
            }),
            Ok(payload),
        ) => to == typed_to && generation == typed_generation && payload == signal,
        _ => false,
    };
    assert!(
        same,
        "fast relay parse differs from the typed parse: {fast:?} vs {typed:?}"
    );
}

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        check_fast_path(text);
    }
    if let Ok(message) = serde_json::from_slice::<ClientMessage>(data) {
        let _ = serde_json::to_string(&message);
        let _ = rmp_serde::to_vec_named(&message);
    }
    if let Ok(message) = serde_json::from_slice::<ServerMessage>(data) {
        let _ = serde_json::to_string(&message);
        let _ = rmp_serde::to_vec_named(&message);
    }
    if let Ok(message) = rmp_serde::from_slice::<ClientMessage>(data) {
        let _ = serde_json::to_string(&message);
        let _ = rmp_serde::to_vec_named(&message);
    }
    if let Ok(message) = rmp_serde::from_slice::<ServerMessage>(data) {
        let _ = serde_json::to_string(&message);
        let _ = rmp_serde::to_vec_named(&message);
    }
});
