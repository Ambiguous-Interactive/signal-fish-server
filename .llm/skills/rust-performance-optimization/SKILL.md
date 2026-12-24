---
name: rust-performance-optimization
description: >-
  Apply project guidance for Rust performance optimization. Use when optimizing hot paths,
  reducing allocations, or profiling performance-critical code.
---

# Rust Performance Optimization

---

## When to Use

- Reducing heap allocations in hot paths
- Choosing between collection types (`SmallVec`, `DashMap`, etc.)
- Configuring release profiles or alternative allocators
- Profiling with `criterion`, `flamegraph`, or `perf`
- Optimizing string handling or serialization

---

## When NOT to Use

- Premature optimization before profiling
- Code correctness issues (fix bugs first, then optimize)
- API design decisions (see [API Design Guidelines](../api-design-guidelines/SKILL.md))

---

## TL;DR

- Use `with_capacity()` for all collections where the size is known or estimable.
- Prefer `SmallVec`, `Bytes`, and `Arc<str>` over heap-heavy alternatives.
- Use `DashMap`/`FxHashMap` over `HashMap` in hot paths.
- Profile before optimizing — use `criterion` for benchmarks and the `profiling` build with `perf` for CPU profiles.
- Avoid cloning in hot paths; use `Bytes` for zero-copy network data.

---

## Release Profile Configuration

This project's [Cargo.toml](../../../Cargo.toml) already has optimized release profiles (`lto = "thin"`,
`codegen-units = 1`, `strip = true`, `opt-level = 3` for deps).
Use `lto = "fat"` only if benchmarks show measurable gain.
Consider `panic = "abort"` for production binaries (smaller binary, no unwind overhead).

---

## Alternative Allocators

Consider `tikv-jemallocator` (multi-threaded server workloads) or `mimalloc` (good cross-platform default).
Neither is currently in project dependencies. Benchmark before committing —
the default is often fine for I/O-bound servers.

The [2026-12-05 allocator evaluation](../../../docs/development/allocator-evaluation.md)
kept the system allocator. A pure cross-thread handoff control showed a 2.4x
wall gain for `jemalloc`, but the production relay and real-socket capacity
cells showed no CPU or latency gain and about 26-48% more resident memory.
Re-run `benches/relay_allocator_runtime.rs` with its `handoff` control before
reconsidering this decision.

```rust
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
```

---

## Heap Allocation Reduction

```rust
// ✅ Pre-allocation
let mut players: Vec<Player> = Vec::with_capacity(room.max_players());
let mut map: HashMap<K, V> = HashMap::with_capacity(expected_entries);

// ✅ SmallVec — stack for ≤8 elements, heap otherwise
use smallvec::SmallVec;
let players: SmallVec<[PlayerId; 8]> = SmallVec::new();

// ✅ Box<[T]> / Arc<str> over heavier alternatives
let frozen: Box<[Player]> = players.into_boxed_slice();  // Saves capacity field
let name: Arc<str> = "room_alpha".into();  // One fewer indirection vs Arc<String>
```

Use `tracing`/`log` macros (format lazily) instead of `format!()` in log calls.
See [Observability And Logging](../observability-and-logging/SKILL.md).

For exact allocation tests on a Tokio runtime, let startup tasks run before
opening the measurement region. When the clock is paused, check that it did
not advance during the region. Tokio can advance a paused clock while idle.

---

## Hashing Alternatives

| Hasher | When |
|--------|------|
| `FxHash` | Integer/pointer keys, trusted input |
| `AHash` | General purpose, untrusted input |
| `DashMap` | Concurrent reads/writes (uses AHash internally) |
| `std SipHash` | Only when HashDoS resistance is paramount |

This project uses `DashMap` for concurrent access.
Add `rustc-hash`/`ahash` to `Cargo.toml` for single-threaded hot-path maps.

---

## Type Size Optimization

```rust
// ✅ Box large variants to keep enum size small
enum Message {
    Ping,
    Data(Box<LargePayload>),  // 8 bytes (pointer) vs entire LargePayload size
}

// ✅ Use smaller integer types where range permits
struct RoomConfig {
    max_players: u16,   // Not usize — rooms don't have 2^64 players
    timeout_secs: u16,  // Not u64 — max ~18 hours is plenty
}

// ✅ Assert sizes at compile time
const _: () = assert!(std::mem::size_of::<Message>() <= 64);
```

---

## Iterator Optimization

```rust
// Chain iterators — avoid intermediate collections
let active_count = players.iter().filter(|p| p.is_connected()).count();

// Use extend() instead of collect+append
let mut all = Vec::with_capacity(room_a.len() + room_b.len());
all.extend(room_a.iter());
all.extend(room_b.iter());

// filter_map instead of filter + map
let ids: Vec<PlayerId> = players.iter()
    .filter_map(|p| p.is_connected().then_some(p.id))
    .collect();

// .copied() for Copy types
let ids: Vec<u32> = id_refs.iter().copied().collect();
```

---

## Zero-Copy Patterns

This project uses `bytes::Bytes` extensively for network data:

```rust
use bytes::Bytes;

// ✅ Bytes: reference-counted, zero-copy slice/clone
let data: Bytes = Bytes::from(raw_data);
let slice = data.slice(0..100);    // No copy — shares underlying buffer
broadcast(data.clone());           // Cheap Arc increment, not memcpy

// ✅ Use Cow when data might or might not need modification
fn process(input: &[u8]) -> Cow<'_, [u8]> {
    if needs_transform(input) { Cow::Owned(transform(input)) }
    else { Cow::Borrowed(input) }  // Zero-copy for the common case
}
```

---

## Cache-Friendly Data Structures

Prefer struct-of-arrays for batch processing. Use `Vec<T>` (contiguous storage) over `LinkedList`.

```rust
// Struct-of-arrays for batch processing
struct Players { ids: Vec<PlayerId>, positions: Vec<Position>, health: Vec<u16> }
```

---

## Profiling Tools

| Tool | Purpose | Command |
|------|---------|---------|
| `criterion` | Micro-benchmarks | `cargo bench` |
| `perf` + `inferno` | Whole-process CPU profile | `cargo build --profile profiling`, then [CPU Profiling](../../../docs/development.md#cpu-profiling) |
| `DHAT` | Heap profiling | `valgrind --tool=dhat` |
| `cargo-bloat` | Binary size analysis | `cargo bloat --release` |

```rust
// Criterion benchmark example
fn bench_room_lookup(c: &mut Criterion) {
    let server = setup_server_with_rooms(1000);
    c.bench_function("room_lookup", |b| {
        b.iter(|| server.find_room(black_box(&test_room_code())))
    });
}
criterion_group!(benches, bench_room_lookup);
criterion_main!(benches);
```

---

## Avoid Cloning in Hot Paths

Use references/borrows, `Arc` for shared ownership, and `Bytes` for network data (O(1) clone via refcount bump).

```rust
let shared_msg = Bytes::from(message);
for peer in peers { peer.send(shared_msg.clone()).await?; }  // Just bumps refcount
```

See [Rust Idioms And Patterns](../rust-idioms-and-patterns/SKILL.md) for `clone_from()` and `Cow<str>` patterns.

---

## Measured Decisions (#1921)

Server CPU per receipt, local aarch64 and AWS (c6g.large, c6i.large). The
[evaluation record](../../../docs/development/json-io-evaluation.md) has each method, and
[games per server](../../../docs/development/games-per-server.md) has the #2014 slices.

| Change | Result | Status |
|--------|--------|--------|
| Coalesce ready frames into one flush (#1928) | -22.9% C16 local, -8.9% C4 c6g | Kept |
| Relay `GameData` payloads as raw JSON (#1929) | -4.5% C4 local, -13.1% C4 c6g | Kept |
| Fewer tokio `Notify` wakeups per delivery (#1941) | -4.6% C16 local, -6.5% C16 c6g | Kept |
| Yield before the live drain while a connection coalesces (#2009) | -15.0% C4 c6g, -43.8% C16 c6i; t4g.micro capacity 280 to 400+ msg/s | Kept; a yield on every drain cost +5.2% C2 c6g |
| PGO release builds (#1931, `scripts/pgo-train.sh`) | -14% to -25% | Kept: each release trains its profiles |
| `target-cpu=neoverse-n1` or `x86-64-v3` (#1931) | Inside the noise | Rejected |
| sonic-rs on the relay path (#1930) | +2.0% C2, -0.8% C4 c6g | Rejected |
| Timer and wakeup churn (#1927) | Timer at most 4.8% of CPU | Rejected |
| Less memory per idle connection (#2019) | t4g.micro near-idle rooms 3,410 to 14,230 (v0.16.3 to v0.17.0) | Kept |
| aws-lc-rs as the TLS provider (#2041) | t4g.micro G2 880 against 968 rooms | Rejected |
| Kernel TLS (#2023) | +6% to +7% CPU per frame on the t4g.micro; more games in no cell | Rejected and removed |
| io_uring sockets (#2022) | At most 2.5% to 6.0% of t4g.micro CPU to save | Parked before any code |
| One thread for each larger room (#2021, `server.core_runtimes`) | t4g.micro G8 +20% to +26%, G2 -9% to 0%; c7g.xlarge G8 +46% to +54% | Accepted: in release builds, off by default |
| `global_queue_interval(1)` on the tokio runtime (#2124) | t4g.micro G8 158 to 173 rooms, G2 1,287 to 1,226 | Not accepted: worse G2 tail |

A new dependency needs a gain of 5% or more in one aarch64 cell. A WebSocket
library swap needs tungstenite at 15% or more of server CPU; the AWS profiles
show 4.8-7.5%. Kernel time is the largest bucket (34-49%), with TCP transmit,
softirq handling and the network driver on top.

---

## Agent Checklist

- [ ] `Vec::with_capacity()` / `HashMap::with_capacity()` used where size is known
- [ ] `SmallVec` for small-but-growable collections (≤8 elements typical)
- [ ] `Bytes` for shared network data (not `Vec<u8>.clone()`)
- [ ] `DashMap` for concurrent maps, not `Mutex<HashMap>`
- [ ] No `collect()` into intermediate `Vec` unless needed
- [ ] `extend()` instead of `collect()` + `append()`
- [ ] Large enum variants boxed
- [ ] `Arc<str>` over `Arc<String>` for shared strings
- [ ] `clone_from()` when reusing allocations
- [ ] Hot paths profiled with `criterion` before micro-optimizing
- [ ] Code on the relay/serialization paths adds zero allocations per message:
      run the deterministic ceiling benches after touching them (they gate the
      `Relay Allocation Ceilings` CI job, so a missed ceiling fails CI even when
      every test passes):
      `cargo bench --locked --bench relay_allocations --features allocation-tracking`
      and `cargo bench --locked --bench relay_serialization_allocations --features allocation-tracking`
      (PR #737: one `Vec` allocation per converted relay broke the checked-in
      mixed-source ceiling; the fix was a fixed-capacity stack array sized by
      the enforced limit)
- [ ] Inbound parser changes: run
      `cargo bench --locked --bench client_message_parse_allocations --features allocation-tracking`
      (same CI job; frozen corpus, per-case ceilings) and compare
      `client_message_parse` timings before and after (#1924)
- [ ] Server CPU attribution: profile with "CPU Profiling" in
      `docs/development.md` and bucket the samples with
      `scripts/perf_cpu_buckets.py`. On the WSL2 host each clock read is a
      syscall (0.4-0.8 us), so confirm clock and timer results on Graviton (#1926)

---

## Related Skills

- [Async Rust Best Practices](../async-rust-best-practices/SKILL.md) — Async performance and task management
- [Rust Idioms And Patterns](../rust-idioms-and-patterns/SKILL.md) — Iterator patterns and zero-cost abstractions
- [Dependency Management Cargo](../dependency-management/SKILL.md) — Alternative crate recommendations
- [Observability And Logging](../observability-and-logging/SKILL.md) — Metrics for performance monitoring
