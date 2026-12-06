//! Runtime benchmark for production inbound client-message parsing (#1924).
//!
//! Each iteration parses one frozen frame through the production parser,
//! sizes its payload, and drops the message. Criterion reports the time per
//! parse and the frame bytes per second. The allocator is not instrumented
//! here; `client_message_parse_allocations` owns the allocation gate.
//!
//! Run explicitly:
//!
//! ```text
//! cargo bench --locked --bench client_message_parse --features allocation-tracking
//! ```

#[path = "support/client_message_corpus.rs"]
mod client_message_corpus;

use client_message_corpus::verified_cases;
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use signal_fish_server::websocket::allocation_benchmark::parse_client_text;
use std::hint::black_box;

fn client_message_parse(criterion: &mut Criterion) {
    let cases = verified_cases();
    let mut group = criterion.benchmark_group("client_message_parse");
    for case in &cases {
        println!(
            "case {}: type {}, frame {} B, payload {} B",
            case.name,
            case.type_name,
            case.frame.len(),
            case.payload_len
        );
        group.throughput(Throughput::Bytes(case.frame.len() as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(case.name),
            case.frame,
            |bencher, frame| bencher.iter(|| parse_client_text(black_box(frame))),
        );
    }
    group.finish();
}

criterion_group!(benches, client_message_parse);
criterion_main!(benches);
