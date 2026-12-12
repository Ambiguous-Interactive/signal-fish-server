//! Runtime benchmark for the #1930 SIMD JSON parser bake-off.
//!
//! Each iteration decodes one frame of the frozen #1924 corpus with one
//! parser arm (`support/json_bakeoff.rs`), sizes its payload, and drops the
//! message. The `json_bakeoff_typed` group times the typed parse with
//! serde_json, sonic-rs, and simd-json. The `json_bakeoff_relay` group times
//! the production relay path of a connection without token binding with
//! serde_json and with sonic-rs. Before it times anything, the bench checks
//! that every arm decodes every corpus frame as production does, and it
//! refuses to run when one does not.
//!
//! The allocator is not instrumented here; `json_parser_bakeoff_allocations`
//! counts the allocations. Run explicitly:
//!
//! ```text
//! cargo bench --locked --bench json_parser_bakeoff --features json-bakeoff
//! ```

#[path = "support/client_message_corpus.rs"]
mod client_message_corpus;
#[path = "support/json_bakeoff.rs"]
mod json_bakeoff;

use client_message_corpus::verified_cases;
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use json_bakeoff::{differences, Arm, RELAY_ARMS, TYPED_ARMS};
use std::hint::black_box;

fn bakeoff_group(criterion: &mut Criterion, group_name: &str, arms: &[Arm]) {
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
    let mut group = criterion.benchmark_group(group_name);
    for case in &cases {
        println!(
            "case {}: type {}, frame {} B, payload {} B",
            case.name,
            case.type_name,
            case.frame.len(),
            case.payload_len
        );
        group.throughput(Throughput::Bytes(case.frame.len() as u64));
        for arm in arms {
            group.bench_with_input(
                BenchmarkId::new(arm.name, case.name),
                case.frame,
                |bencher, frame| bencher.iter(|| (arm.parse)(black_box(frame))),
            );
        }
    }
    group.finish();
}

fn json_bakeoff_typed(criterion: &mut Criterion) {
    bakeoff_group(criterion, "json_bakeoff_typed", TYPED_ARMS);
}

fn json_bakeoff_relay(criterion: &mut Criterion) {
    bakeoff_group(criterion, "json_bakeoff_relay", RELAY_ARMS);
}

criterion_group!(benches, json_bakeoff_typed, json_bakeoff_relay);
criterion_main!(benches);
