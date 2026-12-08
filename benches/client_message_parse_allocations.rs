//! Allocation gate for production inbound client-message parsing (#1924).
//!
//! Each case parses one frozen frame through the production parser of a
//! connection without token binding, sizes its payload, and drops the
//! message. Since #1929, a `GameData` frame that the fast relay parse takes
//! keeps an owned copy of its payload as sent and builds no
//! `serde_json::Value`; every other frame takes the typed parse. The gate fails when a case uses more
//! allocation operations or bytes per parse than its checked-in ceiling, or
//! when a sample does not free everything it allocates.
//!
//! Run explicitly:
//!
//! ```text
//! cargo bench --locked --bench client_message_parse_allocations --features allocation-tracking
//! ```

#[path = "support/client_message_corpus.rs"]
mod client_message_corpus;

use client_message_corpus::{verified_cases, Case};
use signal_fish_server::protocol::raw_relay::parse_raw_game_data;
use signal_fish_server::websocket::allocation_benchmark::parse_client_text_raw;
use stats_alloc::{Region, Stats, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;
use std::hint::black_box;

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

const PARSES_PER_SAMPLE: usize = 256;
const REPEATS: usize = 5;

/// Per-parse ceilings: allocation operations (allocations plus
/// reallocations), reallocations, and allocated bytes. Each ceiling equals
/// the value measured when the gate was added; lower it when a change
/// removes work.
const CEILINGS: &[(&str, usize, usize, usize)] = &[
    ("game_data_float_64_type_first", 3, 0, 80),
    ("game_data_float_64_data_first", 11, 2, 1917),
    ("game_data_float_256_type_first", 3, 0, 272),
    ("game_data_float_256_data_first", 29, 12, 4221),
    ("game_data_float_1024_type_first", 3, 0, 1040),
    ("game_data_float_1024_data_first", 95, 46, 13693),
    ("game_data_float_4096_type_first", 3, 0, 4112),
    ("game_data_float_4096_data_first", 353, 178, 52349),
    ("game_data_padding_64_type_first", 1, 0, 64),
    ("game_data_padding_64_data_first", 6, 0, 1193),
    ("game_data_padding_256_type_first", 1, 0, 256),
    ("game_data_padding_256_data_first", 6, 0, 1385),
    ("game_data_padding_1024_type_first", 1, 0, 1024),
    ("game_data_padding_1024_data_first", 6, 0, 2153),
    ("game_data_padding_4096_type_first", 1, 0, 4096),
    ("game_data_padding_4096_data_first", 6, 0, 5225),
    ("signal_sdp_offer", 12, 8, 9747),
    ("v3_sample_01_Authenticate", 7, 0, 153),
    ("v3_sample_02_RoomOperation", 3, 0, 176),
    ("v3_sample_03_RoomOperation", 3, 0, 176),
    ("v3_sample_04_RoomOperation", 3, 0, 176),
    ("v3_sample_05_GameData", 3, 0, 48),
    ("v3_sample_06_GameData", 1, 0, 22),
    ("v3_sample_07_Signal", 6, 2, 723),
    ("v3_sample_08_Signal", 3, 0, 696),
    ("v3_sample_09_TransportStatus", 0, 0, 0),
    ("v3_sample_10_Authenticate", 7, 0, 153),
    ("v3_sample_11_RoomOperation", 3, 0, 176),
];

fn sample(case: &Case) -> Stats {
    let region = Region::new(GLOBAL);
    for _ in 0..PARSES_PER_SAMPLE {
        black_box(parse_client_text_raw(black_box(case.frame)).ok());
    }
    region.change()
}

/// Check that the measured parser decodes the case: the corpus tag, and the
/// payload length that the server charges. A frame that the fast relay
/// parse takes charges its payload as sent; every other frame charges the
/// canonical length that the corpus records.
fn verify_measured_parse(case: &Case) {
    let Ok((type_name, payload_len)) = parse_client_text_raw(case.frame) else {
        panic!("production parse refused corpus case {}", case.name);
    };
    let expected_len = parse_raw_game_data(case.frame)
        .map_or(case.payload_len, |message| message.payload().get().len());
    assert_eq!(
        (type_name, payload_len),
        (case.type_name, expected_len),
        "production parse changed corpus case {}",
        case.name
    );
}

fn repeated_sample(case: &Case) -> Stats {
    verify_measured_parse(case);
    // Warm any lazy process state outside the measured samples.
    black_box(parse_client_text_raw(case.frame).ok());
    let first = sample(case);
    for repeat in 1..REPEATS {
        let observed = sample(case);
        assert_eq!(
            observed, first,
            "{} allocation sample {repeat} drifted; background work contaminated the \
             measurement",
            case.name
        );
    }
    assert_eq!(
        first.allocations, first.deallocations,
        "{} must free every allocation inside the sample",
        case.name
    );
    first
}

fn per_parse(total: usize, name: &str, what: &str) -> usize {
    assert_eq!(
        total % PARSES_PER_SAMPLE,
        0,
        "{name} {what} ({total}) is not the same for every parse"
    );
    total / PARSES_PER_SAMPLE
}

fn main() {
    println!(
        "case,type,frame_bytes,payload_len,parses,allocations,reallocations,deallocations,\
         bytes_allocated,allocation_ops_per_parse,reallocations_per_parse,bytes_per_parse"
    );
    let cases = verified_cases();
    for (name, ..) in CEILINGS {
        assert!(
            cases.iter().any(|case| case.name == *name),
            "ceiling {name} has no corpus case"
        );
    }
    let mut failures = Vec::new();
    for case in &cases {
        let stats = repeated_sample(case);
        let operations = per_parse(
            stats.allocations + stats.reallocations,
            case.name,
            "allocation operations",
        );
        let reallocations = per_parse(stats.reallocations, case.name, "reallocations");
        let bytes = per_parse(stats.bytes_allocated, case.name, "allocated bytes");
        println!(
            "{},{},{},{},{PARSES_PER_SAMPLE},{},{},{},{},{operations},{reallocations},{bytes}",
            case.name,
            case.type_name,
            case.frame.len(),
            case.payload_len,
            stats.allocations,
            stats.reallocations,
            stats.deallocations,
            stats.bytes_allocated,
        );
        let Some(&(_, max_operations, max_reallocations, max_bytes)) =
            CEILINGS.iter().find(|(name, ..)| *name == case.name)
        else {
            failures.push(format!(
                "{} has no checked-in allocation ceiling",
                case.name
            ));
            continue;
        };
        for (what, observed, ceiling) in [
            ("allocation operations", operations, max_operations),
            ("reallocations", reallocations, max_reallocations),
            ("allocated bytes", bytes, max_bytes),
        ] {
            if observed > ceiling {
                failures.push(format!(
                    "{} used {observed} {what} per parse; the ceiling is {ceiling}",
                    case.name
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "client-message parse allocation ceilings failed:\n{}",
        failures.join("\n")
    );
}
