//! Runtime benchmark for production inbound client-message parsing (#1924).
//!
//! Each iteration parses one frozen frame through the production parser,
//! sizes its payload, and drops the message. Criterion reports the time per
//! parse and the frame bytes per second. The allocator is not instrumented
//! here; `client_message_parse_allocations` owns the allocation gate.
//!
//! The `client_message_parse_raw` group times the same frames with the fast
//! relay parse first (#1929). For a frame that the fast path takes, it sizes
//! the payload as sent and builds no `serde_json::Value`. Other frames fall
//! back to the production parser.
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
use signal_fish_server::protocol::raw_relay::parse_raw_relay;
use signal_fish_server::websocket::allocation_benchmark::{
    parse_client_text, parse_client_text_raw,
};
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

fn client_message_parse_raw(criterion: &mut Criterion) {
    let cases = verified_cases();
    let mut group = criterion.benchmark_group("client_message_parse_raw");
    for case in &cases {
        let fast = parse_raw_relay(case.frame).is_some();
        let Ok((type_name, payload_len)) = parse_client_text_raw(case.frame) else {
            panic!("raw parse refused corpus case {}", case.name);
        };
        assert_eq!(
            type_name, case.type_name,
            "raw parse changed the type of corpus case {}",
            case.name
        );
        println!(
            "case {}: fast path {fast}, payload {payload_len} B",
            case.name
        );
        group.throughput(Throughput::Bytes(case.frame.len() as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(case.name),
            case.frame,
            |bencher, frame| bencher.iter(|| parse_client_text_raw(black_box(frame))),
        );
    }
    group.finish();
}

criterion_group!(benches, client_message_parse, client_message_parse_raw);
criterion_main!(benches);
