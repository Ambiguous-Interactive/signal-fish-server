//! Deterministic production instruction-count workloads for Callgrind (#2181).
//!
//! Each invocation runs one fixed single-thread workload over the frozen
//! client-message corpus or the frozen relay serialization fixture. Run it
//! under `valgrind --tool=callgrind --collect-atstart=no
//! --toggle-collect=<measure function>`. `scripts/check-callgrind-ceilings.py`
//! owns the invocation, ceiling, and report.
//!
//! Run explicitly:
//!
//! ```text
//! cargo bench --locked --profile callgrind --bench relay_instruction_counts \
//!   --features allocation-tracking -- parse_typed
//! ```

#[path = "support/client_message_corpus.rs"]
mod client_message_corpus;

#[path = "support/relay_serialization.rs"]
#[allow(dead_code)]
mod relay_serialization;

use axum::extract::ws::Message;
use client_message_corpus::{verified_cases, Case};
use relay_serialization::{Fixture, Scenario};
use sha2::{Digest, Sha256};
use signal_fish_server::protocol::PlayerId;
use signal_fish_server::websocket::allocation_benchmark::{
    parse_client_text, parse_client_text_raw,
};
use std::hint::black_box;

const PARSE_ITERATIONS: usize = 8;
const RELAY_COUNT: usize = 16;
const RELAY_ROOM_SIZE: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParseLedger {
    parses: u64,
    payload_bytes: u64,
    tag_checksum: u64,
}

fn tag_checksum(type_name: &str) -> u64 {
    type_name.as_bytes().iter().fold(0_u64, |checksum, byte| {
        checksum.rotate_left(5) ^ u64::from(*byte)
    })
}

/// Stable boundary calls keep setup and validation outside the measured call.
#[inline(never)]
fn callgrind_start_marker(seed: u64) -> u64 {
    black_box(seed)
}

#[inline(never)]
fn callgrind_end_marker(value: u64) -> u64 {
    black_box(value)
}

fn main() {
    let arguments: Vec<String> = std::env::args()
        .skip(1)
        .filter(|argument| argument != "--bench")
        .collect();
    match arguments.as_slice() {
        [] => run_all(),
        [workload] if workload == "parse_typed" => run_parse_typed(),
        [workload] if workload == "parse_raw" => run_parse_raw(),
        [workload] if workload == "relay_v2_json_binary" => {
            run_relay(Scenario::V2JsonBinary, workload);
        }
        [workload] if workload == "relay_v3_json_text" => {
            run_relay(Scenario::V3JsonText, workload);
        }
        [workload] if workload == "relay_mixed_message_pack_source" => {
            run_relay(Scenario::MixedMessagePackSource, workload);
        }
        _ => {
            eprintln!(
                "usage: relay_instruction_counts [parse_typed|parse_raw|relay_v2_json_binary|\
                 relay_v3_json_text|relay_mixed_message_pack_source]"
            );
            std::process::exit(2);
        }
    }
}

fn run_all() {
    run_parse_typed();
    run_parse_raw();
    run_relay(Scenario::V2JsonBinary, "relay_v2_json_binary");
    run_relay(Scenario::V3JsonText, "relay_v3_json_text");
    run_relay(
        Scenario::MixedMessagePackSource,
        "relay_mixed_message_pack_source",
    );
}

fn run_parse_typed() {
    let cases = verified_cases();
    let ledger = measure_parse_typed(&cases);
    let expected_parses = cases.len() as u64 * PARSE_ITERATIONS as u64;
    let expected_payload_bytes = cases
        .iter()
        .map(|case| case.payload_len as u64)
        .sum::<u64>()
        * PARSE_ITERATIONS as u64;
    let mut expected_tag_checksum = cases.len() as u64;
    for _ in 0..PARSE_ITERATIONS {
        for case in &cases {
            expected_tag_checksum =
                expected_tag_checksum.rotate_left(5) ^ tag_checksum(case.type_name);
        }
    }
    assert_eq!(
        ledger.parses, expected_parses,
        "typed parse workload skipped cases"
    );
    assert_eq!(
        ledger.payload_bytes, expected_payload_bytes,
        "typed parse workload changed its payload ledger"
    );
    assert_eq!(
        ledger.tag_checksum, expected_tag_checksum,
        "typed parse workload changed its type ledger"
    );
    println!(
        "CALLGRIND_WORKLOAD name=parse_typed parses={} payload_bytes={} tag_checksum={}",
        ledger.parses, ledger.payload_bytes, ledger.tag_checksum
    );
}

#[inline(never)]
fn measure_parse_typed(cases: &[Case]) -> ParseLedger {
    let start_seed = callgrind_start_marker(cases.len() as u64);
    let mut ledger = ParseLedger {
        parses: 0,
        payload_bytes: 0,
        tag_checksum: start_seed,
    };
    for _ in 0..PARSE_ITERATIONS {
        for case in cases {
            let (type_name, payload_len) =
                parse_client_text(black_box(case.frame)).expect("frozen corpus case must parse");
            ledger.parses += 1;
            ledger.payload_bytes += payload_len as u64;
            ledger.tag_checksum = ledger.tag_checksum.rotate_left(5) ^ tag_checksum(type_name);
        }
    }
    let ledger = black_box(ledger);
    black_box(callgrind_end_marker(ledger.parses));
    ledger
}

fn run_parse_raw() {
    let cases = verified_cases();
    let verified: Vec<(&str, usize)> = cases
        .iter()
        .map(|case| {
            let (type_name, payload_len) = parse_client_text_raw(case.frame)
                .unwrap_or_else(|error| panic!("raw parse refused {}: {error}", case.name));
            assert_eq!(
                type_name, case.type_name,
                "raw parse changed the type of corpus case {}",
                case.name
            );
            (type_name, payload_len)
        })
        .collect();
    let mut expected = ParseLedger {
        parses: 0,
        payload_bytes: 0,
        tag_checksum: cases.len() as u64,
    };
    for _ in 0..PARSE_ITERATIONS {
        for &(type_name, payload_len) in &verified {
            expected.parses += 1;
            expected.payload_bytes += payload_len as u64;
            expected.tag_checksum = expected.tag_checksum.rotate_left(5) ^ tag_checksum(type_name);
        }
    }
    let ledger = measure_parse_raw(&cases);
    assert_eq!(
        ledger, expected,
        "raw parse workload skipped cases or changed its output ledger"
    );
    println!(
        "CALLGRIND_WORKLOAD name=parse_raw parses={} payload_bytes={} tag_checksum={}",
        ledger.parses, ledger.payload_bytes, ledger.tag_checksum
    );
}

#[inline(never)]
fn measure_parse_raw(cases: &[Case]) -> ParseLedger {
    let start_seed = callgrind_start_marker(cases.len() as u64);
    let mut ledger = ParseLedger {
        parses: 0,
        payload_bytes: 0,
        tag_checksum: start_seed,
    };
    for _ in 0..PARSE_ITERATIONS {
        for case in cases {
            let (type_name, payload_len) = parse_client_text_raw(black_box(case.frame))
                .expect("frozen corpus case must parse");
            ledger.parses += 1;
            ledger.payload_bytes += payload_len as u64;
            ledger.tag_checksum = ledger.tag_checksum.rotate_left(5) ^ tag_checksum(type_name);
        }
    }
    let ledger = black_box(ledger);
    black_box(callgrind_end_marker(ledger.parses));
    ledger
}

fn run_relay(scenario: Scenario, workload: &str) {
    let mut fixture = Fixture::with_relay_count(RELAY_ROOM_SIZE, scenario, RELAY_COUNT);
    let mut frames = Vec::with_capacity(RELAY_COUNT * (RELAY_ROOM_SIZE - 1));
    let measured = measure_relay_serialization(&mut fixture, &mut frames);
    let digest = wire_digest(&frames);
    assert_eq!(
        digest,
        expected_wire_digest(scenario),
        "{workload} measured relay wire digest changed"
    );
    assert_eq!(
        frames.len() as u64,
        measured.materialized,
        "{workload} captured frame count disagrees with the measured ledger"
    );
    println!(
        "CALLGRIND_WORKLOAD name={workload} room_size={} relays={} materialized={} \
         text_frames={} binary_frames={} wire_bytes={} json_encodes={} \
         message_pack_encodes={} message_pack_decodes={} unsupported_format={} \
         output_sha256={digest}",
        RELAY_ROOM_SIZE,
        RELAY_COUNT,
        measured.materialized,
        measured.text_frames,
        measured.binary_frames,
        measured.wire_bytes,
        measured.json_encodes,
        measured.message_pack_encodes,
        measured.message_pack_decodes,
        measured.unsupported_format,
    );
}

#[inline(never)]
fn measure_relay_serialization(
    fixture: &mut Fixture,
    frames: &mut Vec<(PlayerId, Message)>,
) -> relay_serialization::Ledger {
    let start = callgrind_start_marker(RELAY_COUNT as u64);
    let ledger = fixture.run_timed_capture_into(frames);
    let end = callgrind_end_marker(start ^ ledger.materialized);
    black_box(end);
    ledger
}

fn wire_digest(frames: &[(PlayerId, Message)]) -> String {
    let mut digest = Sha256::new();
    for (_, frame) in frames {
        match frame {
            Message::Text(text) => {
                digest.update([0]);
                digest.update((text.len() as u64).to_le_bytes());
                digest.update(text.as_bytes());
            }
            Message::Binary(bytes) => {
                digest.update([1]);
                digest.update((bytes.len() as u64).to_le_bytes());
                digest.update(bytes);
            }
            other => panic!("game-data projector emitted non-data frame: {other:?}"),
        }
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn expected_wire_digest(scenario: Scenario) -> &'static str {
    match scenario {
        Scenario::V2JsonBinary => {
            "f6e7550d6bfabf94854e85e0af17fe4fef9442ad87b5c7dae8f828ebad51a2fc"
        }
        Scenario::V3JsonText => "6df7968184506c610fad591b78f3dcb3d322c304c84a0340b46b3f72a11e1fc7",
        Scenario::MixedMessagePackSource => {
            "4e86b395579c5869a7242ca2497dc4d6fe4026909d141bf9518b6592c3aa8e68"
        }
        _ => panic!("workload has no checked-in instruction digest"),
    }
}
