//! The parser arms of the #1930 SIMD JSON bake-off.
//!
//! Every arm decodes one inbound text frame and returns what the production
//! parser returns: the wire `type` tag and the payload size the server
//! charges. The message is dropped before return, so a timed call covers the
//! parse, the size walk, and the drop.
//!
//! Typed arms decode a `ClientMessage` with its `serde_json::Value` payload,
//! as every frame did before #1929 and as `Signal` frames still do:
//! - `serde_json`: the production typed parse.
//! - `sonic_rs`: `sonic_rs::from_str`.
//! - `simd_json`: `simd_json::serde::from_slice`. simd-json parses in place,
//!   and the server's frame is shared and immutable, so the arm copies the
//!   frame first; the copy is part of its cost.
//! - `simd_json_reuse`: the same, with the frame copy and simd-json's parse
//!   buffers kept between parses, as a connection could keep them.
//!
//! Relay arms decode the production path of a connection without token
//! binding (#1929): a `GameData` frame with `type` first keeps its payload as
//! sent and builds no `Value`; every other frame takes the typed parse.
//! - `serde_json`: the production path. It scans the payload three times: the
//!   envelope skip, the `RawValue` scan, and the payload check.
//! - `sonic_rs`: the same early decline and the same payload check
//!   (`raw_relay::bakeoff`), read through sonic-rs. sonic-rs checks the
//!   payload syntax while it skips it into a `LazyValue`, so it scans the
//!   payload twice. Like production, it keeps an owned copy of the payload.
//!
//! The arms read the same `GameData` fields as production, but they are
//! bench code: parity with serde_json for invalid frames is the job of the
//! differential fuzz target that #1930 requires before any adoption.

use std::cell::RefCell;

use serde::Deserialize;
use signal_fish_server::protocol::raw_relay::{bakeoff, parse_raw_game_data};
use signal_fish_server::protocol::{ClientMessage, DeliveryClass};
use signal_fish_server::websocket::allocation_benchmark::{
    parse_client_text, parse_client_text_raw, summarize_client_message,
};

/// The wire `type` tag and the charged payload size, or the parse error.
pub type Parsed = Result<(&'static str, usize), String>;

/// One parser arm.
pub struct Arm {
    pub name: &'static str,
    pub parse: fn(&str) -> Parsed,
}

/// The typed arms. The first one is the production parse.
pub const TYPED_ARMS: &[Arm] = &[
    Arm {
        name: "serde_json",
        parse: parse_client_text,
    },
    Arm {
        name: "sonic_rs",
        parse: sonic_typed,
    },
    Arm {
        name: "simd_json",
        parse: simd_typed,
    },
    Arm {
        name: "simd_json_reuse",
        parse: simd_typed_reuse,
    },
];

/// The relay arms. The first one is the production parse.
pub const RELAY_ARMS: &[Arm] = &[
    Arm {
        name: "serde_json",
        parse: parse_client_text_raw,
    },
    Arm {
        name: "sonic_rs",
        parse: sonic_relay,
    },
];

/// Decode `text` as a typed message with sonic-rs.
pub fn sonic_typed(text: &str) -> Parsed {
    let message = sonic_message(text)?;
    Ok(summarize_client_message(&message))
}

fn sonic_message(text: &str) -> Result<ClientMessage, String> {
    sonic_rs::from_str(text).map_err(|error| error.to_string())
}

/// Decode `text` as a typed message with simd-json, from a fresh copy.
pub fn simd_typed(text: &str) -> Parsed {
    let message = simd_message(text)?;
    Ok(summarize_client_message(&message))
}

fn simd_message(text: &str) -> Result<ClientMessage, String> {
    let mut frame = text.as_bytes().to_vec();
    simd_json::serde::from_slice(&mut frame).map_err(|error| error.to_string())
}

thread_local! {
    static SIMD_SCRATCH: RefCell<(Vec<u8>, simd_json::Buffers)> =
        RefCell::new((Vec::new(), simd_json::Buffers::default()));
}

/// Decode `text` as a typed message with simd-json, reusing the frame copy
/// and the parse buffers of earlier calls on this thread.
pub fn simd_typed_reuse(text: &str) -> Parsed {
    SIMD_SCRATCH.with(|scratch| {
        let mut scratch = scratch.borrow_mut();
        let (frame, buffers) = &mut *scratch;
        frame.clear();
        frame.extend_from_slice(text.as_bytes());
        let message: ClientMessage = simd_json::serde::from_slice_with_buffers(frame, buffers)
            .map_err(|error| error.to_string())?;
        Ok(summarize_client_message(&message))
    })
}

/// The `GameData` envelope for the sonic-rs relay arm, with the field rules
/// of `ClientMessage::GameData` and the payload kept as sent.
#[derive(Deserialize)]
#[serde(tag = "type", content = "data")]
enum SonicRelayEnvelope<'a> {
    GameData {
        #[serde(borrow)]
        data: sonic_rs::LazyValue<'a>,
        #[serde(default)]
        class: Option<DeliveryClass>,
        #[serde(default)]
        key: Option<u32>,
    },
}

/// Decode `text` on the relay path with sonic-rs.
pub fn sonic_relay(text: &str) -> Parsed {
    if !bakeoff::declines_early_game_data(text) {
        if let Some(payload) = sonic_relay_payload(text) {
            return Ok(("GameData", payload.len()));
        }
    }
    sonic_typed(text)
}

/// An owned copy of the payload of a `GameData` frame that the sonic-rs fast
/// path takes, as production keeps one.
fn sonic_relay_payload(text: &str) -> Option<Box<str>> {
    let SonicRelayEnvelope::GameData { data, class, key } = sonic_rs::from_str(text).ok()?;
    std::hint::black_box((class, key));
    let payload = data.as_raw_str();
    let mut deserializer = sonic_rs::Deserializer::from_str(payload);
    bakeoff::check_payload(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    Some(payload.into())
}

/// Check that every typed arm decodes `text` to the message that serde_json
/// decodes, and that the sonic-rs relay arm keeps the payload that the
/// production fast path keeps. Returns one line per difference.
pub fn differences(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let expected = serde_json::from_str::<ClientMessage>(text)
        .map_err(|error| error.to_string())
        .and_then(|message| serde_json::to_string(&message).map_err(|error| error.to_string()));
    for (name, message) in [
        ("sonic_rs", sonic_message(text)),
        ("simd_json", simd_message(text)),
    ] {
        let observed = message
            .and_then(|message| serde_json::to_string(&message).map_err(|error| error.to_string()));
        if observed != expected {
            found.push(format!(
                "typed {name}: {observed:?}; serde_json: {expected:?}"
            ));
        }
    }
    for (arms, path, reference) in [
        (TYPED_ARMS, "typed", parse_client_text(text)),
        (RELAY_ARMS, "relay", parse_client_text_raw(text)),
    ] {
        for arm in arms {
            let observed = (arm.parse)(text);
            if observed != reference {
                found.push(format!(
                    "{path} {} result {observed:?}; production: {reference:?}",
                    arm.name
                ));
            }
        }
    }
    let production = parse_raw_game_data(text).map(|message| message.payload().get());
    let sonic = if bakeoff::declines_early_game_data(text) {
        None
    } else {
        sonic_relay_payload(text)
    };
    if sonic.as_deref() != production {
        found.push(format!(
            "relay payload sonic_rs {sonic:?}; production {production:?}"
        ));
    }
    found
}
