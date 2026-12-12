//! Allocation counts for the #1930 SIMD JSON parser bake-off.
//!
//! For every frame of the frozen #1924 corpus and every parser arm
//! (`support/json_bakeoff.rs`), this bench decodes the frame 256 times, five
//! times over, and prints the allocation operations and bytes per parse as
//! CSV. A sample must repeat exactly and free everything it allocates. It
//! reports and sets no ceiling: the production ceilings stay in
//! `client_message_parse_allocations`. Run explicitly:
//!
//! ```text
//! cargo bench --locked --bench json_parser_bakeoff_allocations --features json-bakeoff
//! ```

#[path = "support/client_message_corpus.rs"]
mod client_message_corpus;
#[path = "support/json_bakeoff.rs"]
mod json_bakeoff;

use client_message_corpus::{verified_cases, Case};
use json_bakeoff::{differences, Arm, RELAY_ARMS, TYPED_ARMS};
use stats_alloc::{Region, Stats, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;
use std::hint::black_box;

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

const PARSES_PER_SAMPLE: usize = 256;
const REPEATS: usize = 5;

fn sample(arm: &Arm, case: &Case) -> Stats {
    let region = Region::new(GLOBAL);
    for _ in 0..PARSES_PER_SAMPLE {
        black_box((arm.parse)(black_box(case.frame)).ok());
    }
    region.change()
}

fn repeated_sample(arm: &Arm, case: &Case) -> Stats {
    // Warm lazy process and thread state, such as reused parse buffers,
    // outside the measured samples.
    black_box((arm.parse)(case.frame).ok());
    let first = sample(arm, case);
    for repeat in 1..REPEATS {
        let observed = sample(arm, case);
        assert_eq!(
            observed, first,
            "{} {} allocation sample {repeat} drifted; background work contaminated the \
             measurement",
            arm.name, case.name
        );
    }
    assert_eq!(
        first.allocations, first.deallocations,
        "{} {} must free every allocation inside the sample",
        arm.name, case.name
    );
    first
}

fn per_parse(total: usize, arm: &Arm, case: &Case, what: &str) -> usize {
    assert_eq!(
        total % PARSES_PER_SAMPLE,
        0,
        "{} {} {what} ({total}) is not the same for every parse",
        arm.name,
        case.name
    );
    total / PARSES_PER_SAMPLE
}

fn main() {
    let cases = verified_cases();
    for case in &cases {
        let found = differences(case.frame);
        assert!(
            found.is_empty(),
            "corpus case {} decodes differently:\n{}",
            case.name,
            found.join("\n")
        );
    }
    println!(
        "path,arm,case,type,frame_bytes,payload_len,allocation_ops_per_parse,\
         reallocations_per_parse,bytes_per_parse"
    );
    for (path, arms) in [("typed", TYPED_ARMS), ("relay", RELAY_ARMS)] {
        for arm in arms {
            for case in &cases {
                let stats = repeated_sample(arm, case);
                let operations = per_parse(
                    stats.allocations + stats.reallocations,
                    arm,
                    case,
                    "allocation operations",
                );
                let reallocations = per_parse(stats.reallocations, arm, case, "reallocations");
                let bytes = per_parse(stats.bytes_allocated, arm, case, "allocated bytes");
                println!(
                    "{path},{},{},{},{},{},{operations},{reallocations},{bytes}",
                    arm.name,
                    case.name,
                    case.type_name,
                    case.frame.len(),
                    case.payload_len
                );
            }
        }
    }
}
