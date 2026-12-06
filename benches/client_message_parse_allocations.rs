//! Allocation gate for production inbound client-message parsing (#1924).
//!
//! Each case parses one frozen frame through the production parser, sizes its
//! payload, and drops the message. The gate fails when a case uses more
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
use signal_fish_server::websocket::allocation_benchmark::parse_client_text;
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
    ("game_data_float_64_type_first", 6, 1, 1021),
    ("game_data_float_64_data_first", 11, 2, 1917),
    ("game_data_float_256_type_first", 15, 6, 2173),
    ("game_data_float_256_data_first", 29, 12, 4221),
    ("game_data_float_1024_type_first", 48, 23, 6909),
    ("game_data_float_1024_data_first", 95, 46, 13693),
    ("game_data_float_4096_type_first", 177, 89, 26237),
    ("game_data_float_4096_data_first", 353, 178, 52349),
    ("game_data_padding_64_type_first", 4, 0, 681),
    ("game_data_padding_64_data_first", 6, 0, 1193),
    ("game_data_padding_256_type_first", 4, 0, 873),
    ("game_data_padding_256_data_first", 6, 0, 1385),
    ("game_data_padding_1024_type_first", 4, 0, 1641),
    ("game_data_padding_1024_data_first", 6, 0, 2153),
    ("game_data_padding_4096_type_first", 4, 0, 4713),
    ("game_data_padding_4096_data_first", 6, 0, 5225),
    ("signal_sdp_offer", 12, 8, 9747),
    ("v3_sample_01_Authenticate", 7, 0, 153),
    ("v3_sample_02_RoomOperation", 3, 0, 176),
    ("v3_sample_03_RoomOperation", 3, 0, 176),
    ("v3_sample_04_RoomOperation", 3, 0, 176),
    ("v3_sample_05_GameData", 5, 0, 1274),
    ("v3_sample_06_GameData", 3, 0, 646),
    ("v3_sample_07_Signal", 6, 2, 723),
    ("v3_sample_08_Signal", 3, 0, 696),
    ("v3_sample_09_TransportStatus", 0, 0, 0),
    ("v3_sample_10_Authenticate", 7, 0, 153),
    ("v3_sample_11_RoomOperation", 3, 0, 176),
];

fn sample(case: &Case) -> Stats {
    let region = Region::new(GLOBAL);
    for _ in 0..PARSES_PER_SAMPLE {
        black_box(parse_client_text(black_box(case.frame)).ok());
    }
    region.change()
}

fn repeated_sample(case: &Case) -> Stats {
    // Warm any lazy process state outside the measured samples.
    black_box(parse_client_text(case.frame).ok());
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
