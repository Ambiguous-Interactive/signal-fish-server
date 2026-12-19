# JSON and I/O CPU evaluation

Issue [#1921](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1921)
asks how to lower the server CPU cost of each delivered message on ARM64
Graviton (production) and amd64. This record keeps the method, results, and
decision of each slice. Line references are at `fa6fdd61`.

## Decision

The campaign closed on 2026-12-13. Five changes were kept and three were
rejected, each by its registered rule or by the owner's decision on its
measured result. The largest gains came from fewer and larger socket
writes (#1928, #2009) and from PGO release builds (#1931). Each slice
records its method and decision below. By server CPU per receipt:

| Slice | Change | Result | Decision |
| --- | --- | --- | --- |
| #1928 | Coalesce ready frames into one flush | -22.9% in C16 (local); -8.9% in C4 on c6g.large | Kept |
| #1929 | Relay `GameData` payloads as raw JSON | -4.5% in C4 (local); -13.1% in C4 on c6g.large | Kept |
| #1941 | Fewer tokio `Notify` wakeups per delivery | -4.6% in C16 (local); -6.5% in C16 on c6g.large | Kept |
| #2009 | Yield before the live drain while a connection coalesces | -15.0% in C4 on c6g.large; -43.8% in C16 on c6i.large; t4g.micro capacity from 280 to above 400 messages/s | Kept by the owner (one p99 cell over the rule) |
| #1931 | PGO release builds | -14% to -25% on c6g.large and c6i.large | Kept in every release |
| #1931 | `target-cpu` builds, and PGO with `neoverse-n1` | Inside the noise; no gain over PGO | Rejected |
| #1927 | Timer and wakeup churn | Timer at most 4.8% of server CPU | Rejected below threshold |
| #1930 | SIMD JSON (sonic-rs) on the relay path | +2.0% in C2, -0.8% in C4 on c6g.large | Rejected |

- The WebSocket library swap did not start. Its condition is tungstenite
  at 15% or more of server CPU after #1928; the #1939 profiles show
  4.8-7.5%.
- The released v0.16.0 binary, with PGO, uses 15-19% less server CPU per
  receipt than a generic build of the same tag on both AWS hosts (56% in
  C16 on the c6g.large, where the generic build fell behind).
- The server's own TLS (signal-fish-cloud#1320, server work in #1975)
  shipped in v0.16.1, and (b) stands after the rerun on v0.16.2: on a
  t4g.micro, neither topology saturates up to 400 messages/s, and the
  server's own TLS uses 42% less origin CPU per receipt than nginx.
  Regional origins move to it in signal-fish-cloud#1329.
- In the #1939 profiles, kernel time is the largest bucket: 34-49% of
  server CPU, with TCP transmit, softirq handling and the network driver on
  top.

## Evidence at start

The full list is in #1921. The main points:

- No whole-process profile existed. The claim that socket I/O and JSON
  parsing take most CPU (`allocator-evaluation.md`, #1909) is an assumption.
- In #1909, end-to-end server CPU was about 16.3 us per receipt (aarch64,
  2 rooms x 16 players). The in-process relay and JSON loop is about
  0.7-1.4 us per send.
- `send_materialized_frame` (`src/websocket/sending.rs:1733`) sends each
  relayed frame with `SinkExt::send` (feed, then flush). Refusal, teardown,
  and protocol-error frames go through `send_immediate_server_message`
  (`src/websocket/sending.rs:728`), which also calls `SinkExt::send`. Both
  paths flush once per frame per recipient, so each frame takes at least one
  socket write. A partial write can add more writes; #1923 counts the real
  writes.
- Each message creates and drops tokio timers, per write, per inbound frame,
  and per reliable enqueue.
- The server builds a `serde_json::Value` from `GameData.data` and
  `Signal.signal`, walks it for its size, and serializes it again. The
  protocol documentation says the server relays the payload verbatim.
- Production runs CloudFront, then nginx (TLS), then the server, on one
  t4g.micro (Graviton2, 2 vCPU, burstable).
- Release builds set no `target-cpu` and use no PGO.
- The WSL2 development host uses the `hyperv_clocksource_tsc_page`
  clocksource. Each `Instant::now()` there is a syscall. Confirm all clock and
  timer results on Graviton.

## Decision rules

These rules are copied from #1921. Each slice copies them before it measures.

- **Primary measure:** server CPU seconds per 1M receipts. Record user time
  and system time separately.
- **Secondary measures:** p99 scheduled-send-to-receipt latency (relay target
  50 ms or less); socket writes per receipt; frames per flush; context
  switches per receipt; nginx and server CPU in production-shaped runs;
  maximum deliveries per second at p99 of 50 ms or less.
- **Method:** ABBA pairs, at least 5 runs per arm, fixed seed, same host.
  Limit the server to 2 CPUs and 4 GiB. Run the generator outside that limit.
  Keep every attempt. The noise band is the baseline arm's own min-max range.
- **Accept** only when:
  - the median gain is outside the noise band, and exact delivery, wire
    goldens, and allocation ceilings all pass;
  - for a code-only change, the gain is 3% or more;
  - for a new dependency or a build variant, the gain is 5% or more on one
    cell on aarch64, with no amd64 regression outside noise;
  - for a clock or timer change, Graviton confirms the result.
- **Dependencies with internal `unsafe`** (sonic-rs, simd-json, SIMD
  WebSocket crates): put them behind a cargo feature first; show differential
  fuzz parity with serde_json for accept/reject and output bytes; pass a
  `cargo deny` review.
- **Cells.** All use v3 JSON and the Reliable class. Senders in a room share a
  tick, with a seed-derived phase per room.
  - **C2:** 50 rooms x 2 players, 256 B, 60 Hz.
  - **C4:** 25 rooms x 4 players, 256 B, float-heavy, 30 Hz.
  - **C16:** 2 rooms x 16 players, 1 KiB, 500/s, jittered (the #1909 cell).
  - **Saturation:** raise the C4 rate until p99 exceeds 50 ms or the
    generator-lag check fails.
- **Hosts:** local aarch64 for iteration; AWS c6g.large (Neoverse-N1, no CPU
  credits) and c6i.large (amd64), with the generator on a separate instance in
  the same availability zone; one run on a t4g.micro in unlimited mode, behind
  the production nginx config.

## Results

### #1922 profiling build and recipe

Decision: accepted. The campaign profiles the `profiling` Cargo build (release
codegen plus symbols and line tables) with the "CPU Profiling" recipe in
`docs/development.md`.

Proof run, 2026-12-06:

- Host: local aarch64 WSL2, Linux 6.18.58.1, 12 vCPU, clocksource
  `hyperv_clocksource_tsc_page`, `perf_event_paranoid` 2, Yama
  `ptrace_scope` 1, perf 6.1.192, glibc 2.36 with `libc6-dbg`.
- Source: `fa6fdd61` plus this slice.
- Build: the server build took 3 min 20 s and the runner build 3 min 57 s.
  The runner build wrote a server binary with the test-only tokio features to
  `target/profiling/signal-fish-server`. A second `cargo build` put the
  release-feature binary back in 0.3 s.
- Commands: the recipe's step 1 and step 3 blocks in one shell. Later review
  fixes changed only how the blocks find the runner, wait for the server, and
  stop `perf`. The example cell is this run's cell: 4 rooms x 4 players, 250 sends
  per sender per second, 256 B, 1 s warm-up, 10 s window, external endpoint,
  server on CPUs 0-7, runner on CPUs 8-11, `RUST_LOG=info`.
- Result: `valid: true`, 132,000 receipts, p99 2,807 us, 6,102 samples.
- Resolved share: the recipe's last command printed 1.0000. Every sample has
  a named leaf function. Four runs of the block gave 1.0000 each. An
  earlier run without `libc6-dbg` named 92.2% of leaves; all unnamed leaves
  were in `libc`.

First look. This is not a baseline: `perf` was attached, and #1926 owns the
attribution.

- Kernel time was 73% of server CPU (`stime` 2.15 s, `utime` 0.81 s).
- Shares of `cycles:u` samples (the `perf record` default event on this
  host): `__kernel_clock_gettime` (vDSO) 18.6%, outline atomics
  (`__aarch64_*`) 9.7%, `memcpy` 6.0%. Stacks that contain `tungstenite`
  11.2%, and stacks that contain `serde_json` 9.9%.
- A separate run under `strace` counted 163,029 `clock_gettime` syscalls in a
  5 s cell, so the vDSO falls back to the kernel on this host. `strace` made
  that cell invalid (12,483 receipts). Use it for counts only.

### #1923 runner CPU split, context switches, socket writes

Decision: accepted. Capacity runs now record the signals that #1926-#1928
need.

- Every interval sample records server user and system CPU from one
  `/proc/<pid>/stat` read, beside the old total.
- `server_scheduling` records each server thread and the sum of its
  `voluntary_ctxt_switches` and `nonvoluntary_ctxt_switches`.
  `/proc/<pid>/status` counts the main thread only.
- The server wraps each accepted socket in `CountingIo`, below TLS, HTTP, and
  WebSocket framing. `/metrics/prom` exports
  `signal_fish_socket_{writes,write_bytes,reads,read_bytes}_total`. The
  counters are process-wide, because the accept paths have no server handle.
  They count every HTTP request, metrics scrapes too. The
  `bind_serve_listener` seam is not counted.
- `summary.json` gains `server_resources`: CPU in exact milliseconds, context
  switches matched per thread, and socket calls between the first and last
  successful samples. Replay derives it from `intervals.jsonl`. The artifact
  schema is 12 (13 with room spool).

Live finding: the small runner cell (336 receipts) made 372 server socket
writes over the server lifetime, one write per relayed frame plus HTTP. The
sample window held 293 writes: the first sample comes one sample interval
(250 ms) after the epoch, and 48 warm-up receipts arrived before it. Divide
window counts only by receipts inside the same window.

Wrapper cost, 2026-12-06. Source `17374805` (A) against this slice (B).
Release builds; C16 (2 rooms x 16 players, 500 sends per sender per second,
1 KiB, 1 s warm-up, 4 s window, seed 1, 1,200,000 receipts per run); order
A B B A A B; server on CPUs 0-7 and runner on CPUs 8-11, as in #1909. At
about 17 us per receipt this cell needs about 4 CPUs, so the 2-CPU rule
would saturate it. Server CPU is `utime + stime` ticks (10 ms) over the run.
Rounds 3 and 4 also ran `perf stat -e instructions:u,cycles:u -p` on the
server for the runner's lifetime. Every run was valid.

| Round | B variant | A ticks (median) | B ticks (median) | A user insns (median) | B user insns (median) |
| --- | --- | --- | --- | --- | --- |
| 1 | shared counters | 2050, 2077, 2049 (2050) | 2087, 2103, 2074 (2087) | - | - |
| 2 | per-thread shards | 2048, 1970, 2018 (2018) | 2060, 2081, 2055 (2060) | - | - |
| 3 | per-thread shards | 2038, 1973, 1976 (1976) | 1973, 2012, 1992 (1992) | 15.892 G | 15.975 G |
| 4 | shared counters | 1891, 2038, 2033 (2033) | 1982, 2162, 1917 (1982) | 15.862 G | 15.854 G |

- 2,050 ticks is 17.1 us of server CPU per receipt. About 66% is `stime`.
- Shared counters (rounds 1 and 4): round 1 was 1.8% above A, 10 ticks
  outside A's range. Round 4 was inside noise on CPU, user instructions
  (-0.05%), and cycles. The A medians moved 4% between rounds, so a 2%
  single-round difference is within host drift.
- Per-thread shards were a test of cache-line contention. They added about
  69 user instructions per receipt (+0.5%, thread-local lookup) and saved
  nothing, so the shipped counters use one shared set.
- The decision rules call a code change a gain only at 3% or more. The
  counter cost is below that resolution.

### #1924 inbound parse bench and allocation gate

Decision: accepted. Two benches now measure the production inbound decode.
Slices #1929 and #1930 use them.

- `websocket::allocation_benchmark::parse_client_text` (feature
  `allocation-tracking`) calls the production `parse_client_message` with
  token binding off. It sizes the payload with the production
  `game_data_json_len` and drops the message. The server runs that size walk
  for every Signal and for every GameData relayed in a room (the relay byte
  charge). So the timed region is parse, size, and drop.
- `benches/fixtures/client_message_parse_corpus.tsv` holds 28 frozen frames:
  GameData payloads of exactly 64 B, 256 B, 1 KiB, and 4 KiB, in two shapes
  (float arrays, and one padding string), each with `type` first and with
  `data` first; a Signal whose `signal` value is 3,190 bytes (an SDP offer
  with `\r\n` escapes); and the 11 frames of `v3-client-messages.jsonl`. Both benches
  check the SHA-256 (`be38e7cf...5e4392`) and each case's type and payload
  size before they measure.
- `client_message_parse` (Criterion) reports time per parse and frame bytes
  per second.
- `client_message_parse_allocations` is a required gate in the
  `Relay Allocation Ceilings` CI job. It takes five identical 256-parse
  samples per case, requires every allocation to be freed in the sample, and
  fails above the per-case ceilings. Each ceiling equals the value measured
  here.

Red controls: one changed corpus byte (a frame that still parses) failed the
digest check. One ceiling set one below its value failed the gate with
`used 15 allocation operations per parse; the ceiling is 14`.

Baseline, 2026-12-06. Host: local aarch64 WSL2, Qualcomm CPU (implementer
`0x51`, not Neoverse), Linux 6.18.58.1. Source: `0fc1d341` plus this slice.
Rust 1.94.0, `bench` profile (release: thin LTO, one codegen unit),
serde_json 1.0.154. Two full Criterion passes, each pinned to CPU 3 with
`taskset`. Times are Criterion's middle estimate. MiB/s uses the mean of the
two passes. Allocation counts are per parse and are the same on every run.

| Case | Frame B | Time run 1 | Time run 2 | MiB/s | Alloc ops | Reallocs | Bytes |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `game_data_float_64_type_first` | 100 | 633 ns | 584 ns | 157 | 6 | 1 | 1021 |
| `game_data_float_64_data_first` | 100 | 922 ns | 884 ns | 106 | 11 | 2 | 1917 |
| `game_data_float_256_type_first` | 292 | 2.02 µs | 1.99 µs | 139 | 15 | 6 | 2173 |
| `game_data_float_256_data_first` | 292 | 2.76 µs | 2.82 µs | 100 | 29 | 12 | 4221 |
| `game_data_float_1024_type_first` | 1060 | 7.14 µs | 7.18 µs | 141 | 48 | 23 | 6909 |
| `game_data_float_1024_data_first` | 1060 | 10.29 µs | 10.08 µs | 99 | 95 | 46 | 13693 |
| `game_data_float_4096_type_first` | 4132 | 29.36 µs | 28.84 µs | 135 | 177 | 89 | 26237 |
| `game_data_float_4096_data_first` | 4132 | 39.34 µs | 39.05 µs | 101 | 353 | 178 | 52349 |
| `game_data_padding_64_type_first` | 100 | 322 ns | 317 ns | 299 | 4 | 0 | 681 |
| `game_data_padding_64_data_first` | 100 | 383 ns | 398 ns | 244 | 6 | 0 | 1193 |
| `game_data_padding_256_type_first` | 292 | 362 ns | 357 ns | 775 | 4 | 0 | 873 |
| `game_data_padding_256_data_first` | 292 | 428 ns | 430 ns | 649 | 6 | 0 | 1385 |
| `game_data_padding_1024_type_first` | 1060 | 552 ns | 561 ns | 1817 | 4 | 0 | 1641 |
| `game_data_padding_1024_data_first` | 1060 | 617 ns | 638 ns | 1611 | 6 | 0 | 2153 |
| `game_data_padding_4096_type_first` | 4132 | 1.28 µs | 1.32 µs | 3033 | 4 | 0 | 4713 |
| `game_data_padding_4096_data_first` | 4132 | 1.38 µs | 1.38 µs | 2862 | 6 | 0 | 5225 |
| `signal_sdp_offer` | 3322 | 2.21 µs | 2.34 µs | 1393 | 12 | 8 | 9747 |
| `v3_sample_01_Authenticate` | 285 | 480 ns | 494 ns | 558 | 7 | 0 | 153 |
| `v3_sample_02_RoomOperation` | 127 | 280 ns | 284 ns | 430 | 3 | 0 | 176 |
| `v3_sample_03_RoomOperation` | 191 | 383 ns | 415 ns | 456 | 3 | 0 | 176 |
| `v3_sample_04_RoomOperation` | 136 | 286 ns | 325 ns | 425 | 3 | 0 | 176 |
| `v3_sample_05_GameData` | 101 | 390 ns | 453 ns | 229 | 5 | 0 | 1274 |
| `v3_sample_06_GameData` | 83 | 253 ns | 271 ns | 302 | 3 | 0 | 646 |
| `v3_sample_07_Signal` | 189 | 428 ns | 466 ns | 403 | 6 | 2 | 723 |
| `v3_sample_08_Signal` | 212 | 345 ns | 382 ns | 556 | 3 | 0 | 696 |
| `v3_sample_09_TransportStatus` | 79 | 159 ns | 175 ns | 451 | 0 | 0 | 0 |
| `v3_sample_10_Authenticate` | 281 | 451 ns | 452 ns | 594 | 7 | 0 | 153 |
| `v3_sample_11_RoomOperation` | 131 | 290 ns | 281 ns | 438 | 3 | 0 | 176 |

Findings:

- **Key order.** A frame with `data` before `type` costs 6-48% more time and
  up to twice the allocations and bytes. The adjacently tagged enum must
  buffer the content until it reads the tag. The extra cost is largest for
  float payloads (35-48%). A client that writes `type` first avoids it.
- **Float payloads.** Float arrays decode at 135-157 MiB/s with `type`
  first (about 7 ns per byte) and 99-106 MiB/s with `data` first. A 256 B float payload costs about 2.0 µs per send. Half of the
  allocation operations are reallocations as arrays grow (89 of 177 at 4 KiB).
- **String payloads.** One padding string decodes at 0.3-3.0 GiB/s. The cost
  is mostly fixed: about 320 ns at 64 B and 1.3 µs at 4 KiB, with four
  allocation operations at every size (six with `data` first). For the C16 cell (1 KiB, 15 recipients), the
  decode is about 0.04 µs per receipt, below 1% of the 17 µs measured in
  #1923.
- **SDP offer.** The 3.1 KiB `signal` value costs about 2.3 µs and eight
  reallocations.
  The escaped string grows its buffer step by step.
- **Noise.** Eight of the nine cases at 1 µs or more agree within 3%
  between the passes; the SDP case moved 5.8%. Cases below 1 µs moved
  between -7.9% and +16.3%. Compare parser changes with ABBA pairs, not
  with this table.

No x86-64 host was available for timing. The CI gate runs on x86-64 and
enforces these ceilings there.

### #1925 tick-aligned sends and float-heavy payloads

Decision: accepted. The capacity runner can now send on a shared room tick
and send float-heavy payloads. #1926 and #1928 use the cells below.

- `CAPACITY_RUNNER_SEND_ALIGNMENT=tick-aligned`: send k of every sender in a
  room is due at the same instant. That instant is the send's unjittered base
  plus the room's phase, below a tenth of the period. Room r's phase is a
  seed-derived base plus r times a stride near bound/φ that is coprime with
  the bound. So up to `bound` rooms take distinct phases, spread across the
  window; at 60 Hz the bound is 1,666 us. `jittered`, the default, keeps the
  old per-send jitter and the old timeline. A tick-aligned run refuses churn, because a churn shift moves
  a victim off its room tick. With more than one room it also needs a period
  of at least 20 us, so that rooms can get different phases.
  `tick-spread` (#2016) is the same with a bound of the whole period, so it
  needs a period of at least 2 us.
- `CAPACITY_RUNNER_PAYLOAD_SHAPE=float-heavy`: an `entities` array of
  `{"x","y","z"}` objects fills the payload, and the `padding` string takes the
  remaining bytes. Each value is a whole number of ten-thousandths, so the
  server's parse and re-serialization keep every byte. The block leaves room
  for any u64 sequence. At 256 B the block holds 4 entities (12 floats). The
  block is 65% of the payload, and the float text alone is 38%. At 1 KiB the
  block holds 22 entities: 91% of the payload, and 54% float text. The size
  check compares the payload with one entity and never builds the block, so
  replay of any manifest size stays cheap. `padding`, the default, is the old
  shape.
- The manifest records both settings. Replay rebuilds the schedule and the
  payload-size check from them, so the artifact schema is now 14 (15 with
  room spool).
- The receiver's borrowed fast path reads only padding payloads. Float-heavy
  receipts use the full `Value` parse. This costs runner CPU, not server CPU.

Cells. Run the common line, one cell's line, and the runner. Each slice
sets its own `WARMUP_SECS`, `DURATION_SECS`, and `ENDPOINT`.

```bash
# Common to every cell.
export CAPACITY_RUNNER_ENCODING=v3-json CAPACITY_RUNNER_CLASS=reliable \
  CAPACITY_RUNNER_SEED=1

# C2: 50 rooms x 2 players, 256 B, 60 Hz, shared room tick.
export CAPACITY_RUNNER_ROOMS=50 CAPACITY_RUNNER_PLAYERS=2 \
  CAPACITY_RUNNER_PAYLOAD_BYTES=256 CAPACITY_RUNNER_PAYLOAD_SHAPE=padding \
  CAPACITY_RUNNER_RATE_PER_SENDER=60 CAPACITY_RUNNER_SEND_ALIGNMENT=tick-aligned

# C4: 25 rooms x 4 players, 256 B float-heavy, 30 Hz, shared room tick.
export CAPACITY_RUNNER_ROOMS=25 CAPACITY_RUNNER_PLAYERS=4 \
  CAPACITY_RUNNER_PAYLOAD_BYTES=256 CAPACITY_RUNNER_PAYLOAD_SHAPE=float-heavy \
  CAPACITY_RUNNER_RATE_PER_SENDER=30 CAPACITY_RUNNER_SEND_ALIGNMENT=tick-aligned

# C16: 2 rooms x 16 players, 1 KiB, 500 sends per sender per second, jittered.
export CAPACITY_RUNNER_ROOMS=2 CAPACITY_RUNNER_PLAYERS=16 \
  CAPACITY_RUNNER_PAYLOAD_BYTES=1024 CAPACITY_RUNNER_PAYLOAD_SHAPE=padding \
  CAPACITY_RUNNER_RATE_PER_SENDER=500 CAPACITY_RUNNER_SEND_ALIGNMENT=jittered

# Runner. Each run writes to a fresh output directory.
CAPACITY_RUNNER_OUTPUT_DIR="$(mktemp -d)" cargo test --release \
  --test capacity_runner \
  a_standalone_env_configured_run_writes_artifacts_and_replays -- --ignored
```

Saturation raises the C4 rate until p99 latency exceeds 50 ms or the
generator-lag check fails.

Red control: with the setting plumbed but the schedule unchanged, the
alignment test failed with `r0p1 must share the room tick of r0p0`. The live
test `tick_aligned_float_heavy_run_keeps_exact_bytes_and_replays` relays
256 B float-heavy payloads through a spawned server. Every send and receipt is
exactly 256 B, and replay reproduces the summary. A manifest edited back to
`Jittered` fails replay with an `intended_time` mismatch.

Local check, 2026-12-06. Host: local aarch64 WSL2. Runner built with the
final phase rule. Release server built
from `44d96fec` (this slice does not change server source), started fresh
for each run on CPUs 0-1 with `taskset`; runner on CPUs 4-11; no memory
limit. Seed 1, 2 s warm-up, 10 s window. Order per cell: jittered, aligned,
aligned, jittered. Lag and latency are in ms. Ticks are the server's
`utime + stime` (10 ms) over the runner's lifetime, setup and drain included.

| Run | Cell | Alignment | Receipts | Lag p99 | Lag max | Latency p50 | Latency p99 | Latency max | Window socket writes | Ticks |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | C2 | jittered | 72,100 | 2.4 | 8.1 | 1.8 | 4.3 | 10.6 | 70,668 | 241 |
| 2 | C2 | tick-aligned | 72,100 | 2.3 | 4.8 | 1.8 | 4.1 | 7.9 | 70,669 | 233 |
| 3 | C2 | tick-aligned | 72,100 | 2.3 | 18.7 | 1.8 | 4.2 | 21.1 | 70,656 | 240 |
| 4 | C2 | jittered | 72,100 | 2.3 | 6.1 | 1.8 | 4.2 | 8.2 | 70,656 | 231 |
| 5 | C4 | jittered | 108,300 | 2.1 | 3.8 | 1.8 | 4.4 | 7.7 | 106,256 | 211 |
| 6 | C4 | tick-aligned | 108,300 | 2.1 | 7.1 | 1.6 | 4.2 | 10.6 | 106,256 | 208 |
| 7 | C4 | tick-aligned | 108,300 | 2.1 | 4.2 | 1.7 | 3.6 | 5.5 | 106,256 | 203 |
| 8 | C4 | jittered | 108,300 | 2.6 | 9.0 | 1.9 | 5.8 | 10.7 | 106,256 | 240 |

Findings:

- **Generator lag.** All eight runs are valid, with no generator-lag failure.
  Aligned bursts did not raise p99 lag: 2.1-2.3 ms aligned and 2.1-2.6 ms
  jittered, far below the 250 ms bound. Single maxima reached 18.7 ms aligned
  and 9.0 ms jittered. An earlier set, before the phase rule changed, reached
  22.1 ms aligned and 15.7 ms jittered. Both modes have them, so they are host
  stalls, not bursts. C2 holds 60 Hz on this host.
- **Timer resolution.** The runner wakes each sender with a tokio timer,
  which has 1 ms resolution. Every offset, jitter or room phase, is below a
  tenth of the period: 1.67 ms at 60 Hz. So in both modes, send k of every
  sender wakes on one or two timer ticks. The modes differ mainly inside a
  room, which explains the equal lag. If #1926 or #1928 needs rooms spread
  across the period, widen the room phase bound.
- **Socket writes.** The sample window starts at the first sample, about
  252 ms after the epoch. Window write calls equal the receipts due after
  that point (C2: 70,600; C4: 106,200) plus one per metrics scrape (56),
  within 13 in every run, in both modes. The counter counts write calls, not
  frames. So the totals are consistent with one write per frame, even on a
  shared room tick, but do not prove it. #1928 starts from these totals and
  measures frames per write.
- **CPU.** Two runs per arm is below the five that the decision rules need,
  and the ticks include setup and drain. #1926 measures CPU.

### #1926 baseline CPU attribution

Decision: accepted on local aarch64. The kernel takes most server CPU, and
each receipt takes one socket write, so #1928 goes first. serde_json meets
the gate of #1929 in C4. #1927 and #1930 are rejected below threshold: their
target buckets are below 5% in every cell. The `Notify` hot spot (5.5% of
C16) gets a new slice, #1941. The AWS runs (step 4) moved to #1939, because
this session had no AWS access. #1939 can reopen #1927 and #1930.

Setup, 2026-12-06:

- Host: local aarch64 WSL2, Qualcomm, 12 vCPU (one L2 per core), Linux
  6.18.58.1, clocksource `hyperv_clocksource_tsc_page`. The container has no
  `CAP_PERFMON` and a read-only `/sys`. So `perf` samples user space only, the
  clocksource cannot change, and no cgroup memory limit is possible. Peak RSS
  was at most 18.6 MiB in valid runs and 23.9 MiB in failed ones, so a 4 GiB
  limit would not bind.
- Source `1fbe14f4`, `--profile profiling --features tls`, server binary
  SHA-256 `d649c414...`. The `profiling` profile is release codegen plus
  symbols.
- Each run starts a fresh server with the recipe configuration, `RUST_LOG=info`,
  and `taskset -c 0-1`; the runner uses CPUs 4-11. C16 needs about 4 CPUs
  (#1923), so its server uses CPUs 0-7 and its runner CPUs 8-11. Cells as in
  #1925, seed 1, 2 s warm-up, 10 s window.
- CPU and context switches (summed over `/proc/<pid>/task/*/status`) are over
  the runner's lifetime, setup and drain included, divided by all receipts.
  Socket calls are over the runner's sample window, divided by the receipts
  in that window.
- Run order: 5 rounds of C2, C4, C16; one `perf` run per cell; one `strace`
  run per cell; the clock control; the saturation sweep; one clock-count run
  per cell. All 43 runs, 2 smoke runs, and the clock probe output are kept
  under `progress/`. Every run was valid except the 3 `strace` runs without
  the shim and rates of 360 and above.

Per receipt, median of 5 runs (min-max). CPU in us per receipt equals CPU
seconds per 1M receipts. Each column is its own median, so User plus System
is not CPU.

| Cell | CPU | User | System | Context switches | Socket writes | p99 latency (ms) |
| --- | --- | --- | --- | --- | --- | --- |
| C2 | 37.2 (36.3-41.3) | 14.4 | 23.6 | 0.16 (0.11-0.29) | 1.001 | 5.1 (4.1-5.7) |
| C4 | 22.7 (21.1-23.5) | 9.4 | 13.3 | 0.14 (0.06-0.17) | 1.001 | 5.3 (4.4-5.9) |
| C16 | 18.1 (16.8-18.5) | 6.3 | 11.7 | 0.10 (0.09-0.11) | 1.000 | 12.7 (4.8-579) |

- System time is 62% (C2), 58% (C4), and 65% (C16) of server CPU, as the
  median of the per-run shares.
- Each receipt takes one socket write, in every cell. Socket reads per
  receipt are 1.00 (C2), 0.33 (C4), and 0.06 (C16): one read per send.
- C16 is 6% above #1923 (17.1 us) and 11% above #1909 (16.3 us). Two of the
  six valid C16 runs had a p99 above 400 ms (579 ms in a round, 418 ms in the
  `perf` run), against the 50 ms target. CPU and generator lag were normal in
  both. This record keeps them.
- C2 CPU drifts between sessions on this host. The `perf` run took 46.2 us per
  receipt, and the libc arm of the clock control took 32.5 us. Each bucket
  share uses the CPU split of its own run.

Buckets. `scripts/perf_cpu_buckets.py` classified one `perf` run per cell
(`perf record -F 999 --call-graph dwarf`, named-leaf share 1.0000, `perf
script --no-inline`). `perf_event_paranoid` 2 kept every sample in user space
(`cycles:u`), as `--all-user` does. The kernel row is the `stime` share of the
`perf` run. Shares are of server CPU. One profile gives a standard error of
about 0.25 percentage points for the C2 and C4 rows.

| Bucket | C2 | C4 | C16 |
| --- | ---: | ---: | ---: |
| kernel network and syscalls (`stime`) | 64.3% | 58.1% | 66.2% |
| socket I/O and syscall stubs (user space) | 1.3% | 1.4% | 1.5% |
| tungstenite framing and copies | 2.8% | 2.2% | 1.4% |
| serde_json decode | 1.9% | 4.3% | 0.4% |
| serde_json encode | 1.4% | 4.3% | 0.4% |
| serde_json `Value` tree (drop, size walk) | 0.5% | 1.8% | 0.2% |
| tokio scheduler and I/O driver | 4.2% | 3.5% | 2.7% |
| tokio timer | 1.2% | 1.3% | 4.8% |
| locks and atomics | 6.3% | 6.5% | 7.9% |
| allocation and memcpy | 1.1% | 1.8% | 2.2% |
| clock reads outside tokio | 5.0% | 4.8% | 4.4% |
| tracing | 0.1% | 0.1% | 0.0% |
| other (server code) | 10.0% | 10.0% | 7.7% |

Clock control (H3). Each `clock_gettime` on this host is a syscall: 427-441 ns
(21-31 ns user, 404-410 ns system) in a single-thread loop. A direct read of
the ARM counter (`cntvct_el0`) costs 253-276 ns, because the hypervisor traps
it. So this host has no cheap clock.

- Count: a preloaded library wrapped `clock_gettime` (`dlsym(RTLD_NEXT)`, one
  relaxed atomic add per call) and wrote the calls per clock id at exit. In
  valid runs the server read `CLOCK_MONOTONIC` 14.6 (C2), 7.4 (C4), and 5.3
  (C16) times per receipt. `CLOCK_REALTIME` was below 0.04.
- Shim: a second preloaded library served `CLOCK_MONOTONIC` from `cntvct_el0`
  (279-294 ns per call in the loop). Under `strace`, C2 `clock_gettime`
  syscalls fell from 19.3 to 0.035 per receipt. Without the shim the `strace`
  run fell behind (31,751 of 72,100 receipts, invalid). With it the run was
  valid with all receipts.
- ABBA on C2, 5 runs per arm (order A B B A A B B A A B, A = libc clock):

  | Arm | CPU | User | System |
  | --- | --- | --- | --- |
  | libc clock | 32.5 (29.8-36.2) | 12.2 | 20.3 |
  | counter shim | 27.6 (27.3-29.0) | 18.5 | 9.2 |

  The shim cut CPU by 15%, outside the baseline range. It moved about
  11.1 us of system time per receipt, not the 6.0 us that the loop cost
  predicts. The shim's own reads cost 14.6 x 280-430 ns (the loop cost, or
  the user time that the shim added). So C2 needs about 21-24 us per receipt
  without clock cost, and one clock read costs 0.62-0.77 us in the server.
  Against the round medians, clock reads cost 24-30% (C2), 20-25% (C4), and
  18-23% (C16) of server CPU on this host.
- On Graviton the vDSO reads the counter in user space, so most of this cost
  goes away there. Every other share then rises by about 1.3-1.4x (C2),
  1.25-1.33x (C4), and 1.2-1.3x (C16). #1939 measures that.

Syscalls per receipt in the C2 shim `strace` run: `sendto` 1.006,
`recvfrom` 1.008, `epoll_pwait` 0.075, `futex` 0.050, and `write` 0.032. More
than half of the `write` calls are log lines; the rest are eventfd wakeups.

Saturation (C4, server on 2 CPUs). The rate is sends per sender per second.

| Rate | Receipts/s | Valid | p50 (ms) | p99 (ms) | Lag p99 (ms) | Generator CPUs |
| --- | --- | --- | --- | --- | --- | --- |
| 60 | 18,000 | yes | 2.2 | 4.8 | 2.4 | 0.24 |
| 120 | 36,000 | yes | 2.6 | 5.0 | 2.2 | 0.60 |
| 180 | 54,000 | yes | 2.8 | 10.2 | 2.3 | 1.03 |
| 240 | 72,000 | yes | 2.9 | 5.7 | 2.2 | 1.40 |
| 300 | 90,000 | yes | 3.8 | 86.0 | 2.1 | 1.71 |
| 360 | 108,000 | no | 1,410 | 2,257 | 1.5 | 2.09 |

The 420 and 480 rates also failed. The largest rate with p99 at 50 ms or less
was 240 (72,000 receipts/s, about 1.4 server CPUs at about 20 us per
receipt). At every step the generator negative control passed: lag p99 at
most 2.4 ms and generator CPU at most 2.2 of its 8 CPUs. So the server sets
the limit.

Atomics (step 5). `objdump -d` of the measured binary finds 19,788 calls to
outline-atomic helpers (`ldadd` 14,756, `cas` 3,430, `swp` 806, `ldset` 515,
`ldclr` 161, `ldeor` 120) and 3 tail calls. All 33 LSE instructions are in
the 33 helper bodies; Rust code has none inline. So every atomic
read-modify-write goes through a helper. Helper leaves are 3.0% (C2), 3.5%
(C4), and 8.0% (C16) of server CPU. #1931 uses these counts.

Hot spots, as the share of server CPU in samples whose stack contains a frame
(inlined frames included):

- `tokio::sync::notify`: 4.8% (C2), 4.7% (C4), 5.5% (C16). The callers are
  the receive loop (1.6-2.0%), the watchdog and receive-queue wakeups
  (0.6-0.9%), and the close listener, `send_queued`,
  `InboundProbeActivityGuard::begin`, and drop glue (2.1-2.8% together).
- `MessageCoordinator` methods (the `#[async_trait]` boxes are a part):
  4.1-4.3%.
- `rate_limit`: 0.7-3.6%. `DashMap`: 0.8-1.8% (SipHash 0.8-1.2%).
  `metrics`: 0.1-1.0%. `effective_player_id`: 0 samples.
- `Notify` is the only hot spot outside an open slice that reached 5% (in
  C16), so this record files #1941 for it.
- tungstenite stacks are 3.2-4.7%, far below the 15% trigger for a WebSocket
  library swap.

Hypotheses:

- H1, partly rejected. The kernel takes more than serde_json in every cell.
  In C4, serde_json (10.4%) takes more than tungstenite (2.2%) and more than
  the tokio timer and all `Notify` samples together (5.9%).
- H2, partly confirmed. serde_json decode, encode, and `Value` tree are 10.4%
  in C4, but 3.8% in C2 and 1.0% in C16.
- H3, confirmed. Clock syscalls cost 24-30% of C2 CPU on this host.
- The registered predictions held, except two. System time in C4 was 58%, not
  60% or more, and serde_json in C2 was 3.8%, not 5% or more.

Gate:

- Order by measured share: #1928, then #1929, then #1941. #1931, #1939, and
  signal-fish-cloud#1320 run in parallel.
- #1928: system time is 58-65% of server CPU, and about 45-55% without the
  clock syscalls. It is the largest bucket. Each receipt takes one write.
  If each flush stays in one room tick, coalescing can cut writes by at most
  3x in C4 (3 frames per receiver per tick) and not at all in C2 (1 frame).
  This record does not rule out a flush that spans ticks. C16 has the most
  room, so #1928 sets its frames-per-flush target per cell.
- #1929: the gate is met in C4. serde_json is 10.4% (3.8% in C2, 1.0% in
  C16). Samples with any serde_json frame are at most 10.6%.
- #1941: `Notify` wakeups are 5.5% of C16 (4.8% C2, 4.7% C4), as samples
  with a `Notify` frame.
- #1927: rejected below threshold. Its rule skips the slice when the tokio
  timer bucket is below 5%. The bucket is 1.2% (C2), 1.3% (C4), and 4.8%
  (C16). Without the clock cost of this host, C16 projects to 5.8-6.2%. So
  #1939 reopens #1927 if Graviton shows the timer bucket at 5% or more.
- #1930: rejected below threshold. serde_json decode is at most 4.3% of
  server CPU in every cell (4.5% with inlined frames). Without the clock cost
  of this host, C4 decode projects to 5.4-5.9%. So #1939 reopens #1930 if
  Graviton shows decode at 5% or more.

### #1927 timer and wakeup churn

Rejected: below threshold (#1926). The tokio timer bucket is 1.2% (C2), 1.3%
(C4), and 4.8% (C16) of server CPU. Reopen if #1939 measures it at 5% or
more on Graviton. The `Notify` wakeups moved to #1941.

Confirmed, 2026-12-09: on c6g.large the timer bucket is 3.4-3.5% (#1939
window 2), so this stays closed.

### #1928 coalesced flushes

Decision: accepted under the parent's rule, by the owner's decision on
2026-12-07; see the CPU measurement at the end of this section. That
decision replaces the stricter rule registered before the runs, under
which #1928 was not accepted, because C4 missed three targets. In C16,
server CPU per receipt fell 22.9%, outside noise, with exact delivery in
every run. The tick-aligned hypothesis is rejected: C4 CPU per receipt
fell 2.9%, inside noise, at 1.20 frames per flush, and C2 stayed at 1.00
frames per flush, as the Gate predicted. #1939 re-measures C4 with both
builds on Graviton and reopens #1928 if B's p99 median is above A's range
there too.

Step 1 is a refactor with no behavior change. It prepares the
writer to feed several frames before one flush:

- `project_outbound_frame` (`src/websocket/sending.rs`) decides, without
  socket I/O, what a queued message becomes for one recipient: a frame, a
  drop before write (a v3-only message on a pre-v3 connection), or an
  undeliverable binary payload to report. It can still write log events.
- `send_materialized_frame` is now a size check and `feed`, then `flush`,
  then the egress byte charge. In futures-util 0.3.34, `SinkExt::send` is
  `feed` followed by `poll_flush`, so the await points do not change.
- `write_live_selection` (`src/websocket/batching.rs`) writes one item that
  the live writer loop received.

The write path still flushes once per frame, so step 1 has no CPU
measurement.

Step 2 adds the queue half, with no behavior change:

- `OutboundReceiver::try_recv_coalescible`
  (`src/coordination/outbound_queue.rs`) pops the next item only when
  `try_recv` would select it and it is `GameData`, or `GameDataBinary`
  already in the recipient's format. Such an item normally becomes one
  frame. If the direct binary encode fails, the JSON fallback can make it
  undeliverable, so the writer must handle every projection outcome. A
  control item, a delivery report, a barrier, or binary data that needs a
  format fallback stays queued, and the batch ends there.
- The pop has no protocol-version argument. These two carriers are not
  v3-only, so the same items qualify for v2 and v3 recipients.
- `record_written_by_class` counts the frames of one batch under one queue
  lock.

No production code calls the new pop yet, so step 2 has no CPU measurement.

The batch accounting (issue step 4) lands before the writer, because the
writer needs it:

- `BatchAccounting` (`src/websocket/sending.rs`) owns up to 16 popped items
  inline, with no allocation. After the flush, it counts them as written with
  one queue lock.
- If the write is cancelled first, the drop fences the queue once and counts
  each item as abandoned. With one item, this equals the `SendAccounting`
  drop.

Step 3 is in two parts. The first part adds the writer, which production
code does not call yet:

- `send_coalesced` (`src/websocket/batching.rs`) writes a selected data
  item and the coalescible items already queued behind it, then flushes
  once. It never waits for more items. It stops at queued control, at 16
  items, or at 32 KiB of payload. That is far below the 128 KiB transport
  write buffer, so a feed normally does not write to the socket. The first
  item is not limited by the budget, and a held control reply can still
  start a write. The sink is ready before each pop, so an item stays queued
  until the sink can take it.
- The selected item takes today's single-item path when it is not
  coalescible, when a pending unsupported-format report must go first, when
  an earlier report write left the wire position unknown, or when the
  batcher holds a staged item.
- A later item that cannot join (too large, past the byte budget, or not
  projected as a frame) goes to the batcher before the flush awaits. The
  caller writes it next. If the flush is cancelled, teardown counts it.
  During that one flush, `Latest` supersession and lossy shedding cannot
  reach it, and the next write projects it again.
- The flush deadline is the first item's queued-write deadline. Every later
  item was still queued when the writer computed it, so it already covers
  the oldest reliable item of the batch.
- On a loopback test transport, 8 queued frames reach the socket in one
  write. The single-item path flushes once per frame.

The delivery trace models one in-flight write, so the second part must not
coalesce on a connection with a trace recorder until step 5. The writer is
for live writes only: close-flush writes keep the single-item path.

In part 2, `send_batch` calls `send_coalesced` for a live data write when
`enable_batching` is off (the default). A close flush and a connection with a
trace recorder keep one write per item. This is the first behavior change
of issue #1928. On the loopback test transport, one `write_live_selection`
call now sends 8 queued frames in 1 transport write. Before, it wrote only the
selected frame, and each frame took its own write. Queued control, data,
data now takes 2 writes, not 3.

Step 5 is in two parts. In part 1, `formal/tla/ConnectionTeardown.tla`
models a write that owns up to `MaxBatch` items:

- `WriteFeed` adds one more queued item to the write in progress, and
  `WriteFinish` writes every item of the write with one flush.
- A cancelled write still counts every item it owns as dropped, so the
  `DropAccounting` conservation law holds. `ConnectionTeardown_Small`
  checks `MaxBatch = 2` (396 distinct states, up from 347).
- `WriteFeed` has no close guard, because the close is checked only between
  polls, so a write in progress can still feed items after a close.
- `ConnectionTeardown_DropHeadOnly_ExpectedFailure` seeds a teardown that
  counts only the first item dropped. TLC must report the `DropAccounting`
  violation. Before `WriteFeed` existed, this configuration could not fail.
- `ConnectionTeardown_NoPreemption_ExpectedFailure` pins the zombie-socket
  check in CI: a write that the close cannot preempt must violate
  `NoZombie`.

Step 5 part 2 is in two parts. In part 2a, `DeliveryContractTrace.tla` and
its JSONL compiler accept a coalesced live write:

- `WriterFeed` appends the queue head to the live `inFlight` sequence, up
  to `MaxBatch` (16) items, and a test keeps `MaxBatch` equal to
  `MAX_COALESCED_FRAMES`. The write drains its items in FIFO order, one
  `WriterDrain` each, and the first drain ends the feed phase.
- `WriterFeed` needs an `Open` connection, as `WriterStart` does. A feed
  after another task requests the close is a real schedule, so the
  recorder must report it `Unsupported`.
- `scripts/run-delivery-trace-fixtures.sh` replays the checked-in fixtures
  on pull requests, not only nightly. A three-item coalesced write must
  replay. Four negatives must deadlock at the refused event: a feed after
  the first drain, a 17th feed, a feed after a close request, and a
  `QueueClose` between two drains. Without its guard, each of them
  replays, except the 17th feed, which then violates `TypeOK`.

In part 2b, the trace recorder keeps a FIFO of the items the write in
progress owns, and traced connections coalesce:

- `send_coalesced` records `WriterStart` for the first item, `WriterFeed`
  for each item that joins, and one `WriterDrain` per item after the
  flush, in FIFO order.
- The recorder reports `Unsupported` for a feed after a close request, a
  feed into no feeding live write, a new write while another owns items, a
  drain out of order, and a coalesced write that the close cancels. Each
  label that leaves the in-flight projection wrong ends the projection.
- `send_batch` no longer skips coalescing on a connection with a trace
  recorder. Without the `trace-validation` feature, nothing changes.
- A unit test captures the recorder's JSONL for a three-item coalesced
  write through traced deliveries, then the teardown after it. It must
  equal the checked-in `recorder-coalesced-capture.jsonl`, which the
  fixture runner replays through TLC on pull requests. With the old guard
  restored, the test fails on the trace.
- The nightly production capture does not require a `WriterFeed`: its
  socket test sends no game data. The captured fixture is the
  deterministic evidence instead.

In step 6, `signal_fish_websocket_flush_frames` counts each live write
of queued items by the frames it flushed, with buckets at 1, 2, 4, 8 and
16. A coalesced write records its batch size, and a single-item live
write records 1, a queued `DeliveryReport` included. Close flushes,
Pings, close frames, pending unsupported-format reports and
undeliverable-data notices are not counted. With timer batching on,
every write records 1 frame, because timer batching holds `Latest`
frames but flushes each one alone. `docs/architecture/scaling.md`
explains the difference. The capacity runner records the histogram's
`_sum` and `_count` in every interval sample, so the measurement can
take frames per flush as the ratio of their window deltas.

CPU measurement, 2026-12-07. Host: local aarch64 WSL2, as in #1926. A is
`d2c3178b`, `main` before #1949, which writes one frame per flush. B is
`a5cbb557`, `main` with coalescing and the metric. Both are `--profile
profiling --features tls` (server SHA-256 `22e5ac17...` and `7a292e97...`).
A was built from a worktree into its own target directory, and one runner
binary from B's source drove both arms. The runner build had overwritten B
with a build without `tls`; B was rebuilt with `tls` before any run, and
every run recorded the expected SHA for its arm. The recipe configuration,
CPU sets and per-run method are the ones in #1926: a fresh server per run;
CPU and context switches over the runner's lifetime, divided by all
receipts; socket writes and flushes over the resource-sample window (about
0.25 s to 14 s, so it includes warm-up), divided by the receipts inside it.
As in #1926, C2 and C4 ran the server on 2 CPUs, but C16 ran it on CPUs 0-7,
because C16 needs about 4 CPUs; and the host allows no memory limit (peak
RSS was at most 19.2 MiB). Cells as in #1925, seed 1, 2 s warm-up, 10 s
window. One smoke run per arm in C4 came first (both valid). Then the order
was A B B A A B B A A B, and each position ran C2, C4 and C16: 5 runs per
arm per cell. All 30 runs were valid, and none was discarded.

These targets were registered before the first run. The Gate requires
per-cell frames-per-flush targets, because the issue's "≥ 4 on tick-aligned
cells" cannot hold in C2 or C4 while each flush stays inside one room tick:
one frame per receiver per tick in C2, and three in C4. The Gate does not
rule out a flush that takes queued frames from successive ticks, so this is
an assumption, not a bound. The C2 CPU target is weaker than the issue's ≥
5%; that was this record's choice, because C2 has nothing to coalesce.

- C16 and C4: frames per flush ≥ 1.5, and CPU and system time per receipt ≥
  5% below A's median and below A's minimum;
- C2: CPU per receipt not above A's range;
- every cell: B's p99 median not above A's maximum, and every run valid;
- accept #1928 only if every target holds.

Median of 5 runs (min-max). CPU in us per receipt equals CPU seconds per 1M
receipts. Each column is its own median, so User plus System is not CPU.
Socket writes are per window receipt. A has no flush metric: it writes one
frame per flush by construction, and its 1.000-1.001 writes per receipt
match B's C2 control at 1.00 frames per flush.

| Cell | Arm | CPU | User | System | Context switches | Socket writes | Frames per flush | p99 latency (ms) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| C2 | A | 41.9 (33.4-42.4) | 15.3 | 26.1 (22.3-27.2) | 0.068 | 1.001 | - | 4.31 (3.99-4.70) |
| C2 | B | 41.2 (40.1-42.0) | 14.7 | 26.8 (25.4-28.4) | 0.068 | 1.001 | 1.00 | 4.38 (4.23-4.52) |
| C4 | A | 22.3 (21.6-23.5) | 8.4 | 13.9 (13.4-13.9) | 0.045 (0.043-0.047) | 1.001 | - | 4.58 (4.39-4.60) |
| C4 | B | 21.7 (21.1-21.9) | 8.8 | 13.1 (12.7-13.5) | 0.050 (0.045-0.051) | 0.835 | 1.20 | 4.66 (4.36-4.70) |
| C16 | A | 17.3 (17.0-17.5) | 6.2 | 11.0 (10.8-11.3) | 0.106 (0.102-0.113) | 1.000 | - | 3.22 (2.82-3.32) |
| C16 | B | 13.3 (13.2-13.4) | 4.8 | 8.4 (8.3-8.6) | 0.080 (0.077-0.082) | 0.562 | 1.78 | 2.89 (2.72-3.36) |

- C16 passes every target. CPU fell 22.9%, system time 23.0% and user time
  21.8%, each below A's minimum. There were 0.56 socket writes per receipt
  at 1.78 frames per flush. Context switches fell 24%, and p99 fell 10%,
  inside A's range. System time is 64% of the CPU saved (2.5 of 4.0 us).
- C4 passes system time and validity. System time fell 6.0%, below A's
  minimum, by a margin of 3 ticks of 10 ms (142 against 145). C4 misses
  three targets:
  - CPU fell 2.9%, inside A's range;
  - frames per flush is 1.20, below 1.5 (0.835 socket writes per receipt);
  - B's p99 median is 4.66 ms, 0.06 ms above A's maximum and 1.6% above
    A's median: outside the noise band.
- C4 context switches also rose 11%, above A's range. That was not a target.
- C2 passes. It has 1.00 frames per flush and 1.001 writes per receipt: each
  receiver gets one frame per room tick, so nothing coalesces, as the Gate
  predicted. CPU and p99 are inside A's range.
- Hypothesis, which is about tick-aligned cells: "≥ 4 frames per flush" is
  rejected (C4 1.20, C2 1.00). "CPU per receipt ≥ 5% lower" is rejected (C4
  2.9%, C2 1.7%); jittered C16 fell 22.9%. "p99 does not get worse" is
  rejected in C4. "Most of the drop is system time" holds in C16.
- The issue's Green fails in the same places: frames per flush on
  tick-aligned cells, CPU in C2 and C4, and C4 p99.

- As registered, #1928 is not accepted, because C4 missed three targets.
- The parent's accept rule would hold in C16. It is a code-only change with
  a median gain of 22.9% (at least 3%), outside the noise band, with exact
  delivery in every run. The relay allocation gates and the wire goldens
  passed in CI on #1949-#1953.
- Decision, 2026-12-07: the owner chose the parent's rule. #1928 closes as
  accepted, and coalescing stays. This replaces the rule registered before
  the runs, and the three C4 misses above stand as measured.
- Method exception, approved by the owner on 2026-12-07: C16's server ran on
  CPUs 0-7 with no memory limit, as in #1923 and #1926, not on the parent's
  2 CPUs and 4 GiB. C16 needs about 3.2 CPUs even with coalescing (13.3 us
  per receipt at 240,000 receipts per second) and about 4.1 without it, so a
  2-CPU run would saturate. The container allows no cgroup memory limit, and
  peak RSS was 19.2 MiB, so a 4 GiB limit could not bind.
- Reopen condition: #1939 runs the same A/B in C4 on c6g.large (`d2c3178b`
  against `a5cbb557`, 5 runs per arm, ABBA). If B's p99 median is above A's
  range there too, reopen #1928 for the tick-aligned path.
- Not measured here: saturation (maximum deliveries/s at p99 ≤ 50 ms), the
  AWS hosts (#1939), and nginx reads and TLS records
  (signal-fish-cloud#1320).
- The runs, the build log, the scripts and the analysis are kept locally
  under `progress/20261207-1928-cpu-measurement/`, which is gitignored.

### #1929 raw JSON relay

Gate met: serde_json is 10.4% of C4 (#1926). The work uses six PRs. The
split is in the #1929 plan comment.

Part 1 adds the fast ingress parser `parse_raw_relay`
(`src/protocol/raw_relay.rs`). It has no production caller yet, so this
part has no CPU measurement.

- It takes only a `GameData` or `Signal` frame with `type` before `data`.
  It keeps the payload as a borrowed `RawValue`. Every other frame, and
  every frame that it cannot parse, goes to the typed parse
  (`serde_json::from_str::<ClientMessage>`). So the typed parse alone
  decides each rejection and its error text.
- A visitor that builds nothing checks the payload with the rules of the
  typed `Value` decode: the f64 number range, no lone surrogates, and at
  most 125 levels of nesting inside the envelope and content objects.
- Facts found in serde_json 1.0.157 and serde_derive 1.0.229:
  - The `RawValue` skip has no depth limit and does not check surrogates.
  - With the `raw_value` feature, which axum enables, the `Value` decode
    reads an object whose first key is `$serde_json::private::RawValue` as
    embedded JSON. 1.0.157 refuses a second embedded layer (#1958). The
    fast path refuses every `$serde_json::private::` key at any position
    inside the relay payload. Like the typed parse, it skips unknown
    envelope and content fields without that check. #1960 tracks refusing
    the raw-value key on the typed path too.
  - 1.0.157 also scans each borrowed `RawValue` once more when it creates
    it. So the fast path scans the payload three times: the skip, that
    check, and the payload check. Part 2 measures the cost per size.
  - The typed parse refuses array content, because untagged struct
    variants have no `visit_seq`. It accepts an array envelope and a
    `{"GameData":null}` tag; the fast path leaves both to it.
- Tests:
  - A differential proptest of 1,024 frames varies key order, whitespace,
    unknown keys, duplicates, class and key forms, `1e400`, lone surrogates, and
    nesting depth. Each fast-path result must have the meaning of the typed
    result. When `type` comes first, the tag is a relay string, and the relay
    payload has no serde_json private key, the fast path must accept exactly the
    frames that the typed parse accepts. In a sample of 4,096 frames, 880 took
    the fast path, and 216 of them were `Signal`.
  - A table test pins the depth limit for 120 to 130 levels.
  - The independent review ran about 24 million fuzzed frames against the
    typed parse and found no difference.
  - Nine hand mutations make the tests fail, with the review's two
    `Signal` mutations among them. One more mutation reads the next key
    after `data` but drops the duplicate error. serde_json's `end_map`
    then refuses the unread value, so the result does not change.
  - For the part 5 client assessment: equal `Value`s do not mean equal
    bytes. Duplicate payload keys and number spellings pass through as
    sent.

Part 2, 2026-12-08: parse bench and fuzz. Source `2e9349c3`.

- `parse_raw_relay` is now a hidden public module, so that the fuzz crate
  can call it. The server does not call it yet.
- `websocket::allocation_benchmark::parse_client_text_raw` tries the fast
  path first. For a frame that the fast path takes, it returns the tag and
  the byte length of the payload as sent, and builds no `Value`. Every
  other frame goes to `parse_client_text`. The `client_message_parse_raw`
  Criterion group times it on the frozen #1924 corpus.
- The `decode_protocol` fuzz target now also panics when the fast path
  takes a text frame and the typed parse refuses it or reads a different
  tag, `class`, `key`, `to`, `generation`, or payload `Value`. A 184 s
  local run, seeded with the 28 corpus frames, executed 201,678 inputs and
  found nothing. 566 of the 5,632 inputs in its corpus start as a
  `type`-first relay frame.

Method: the #1924 host, serde_json 1.0.157, Rust 1.94.0, `bench` profile.
ABBA: the typed group, the raw group twice, then the typed group, each
pinned to CPU 3 with 1 s warm-up and 4 s measurement. Gain is the drop
from the typed mean to the raw mean. The typed band is the typed arm's
min-max; a gain inside it is noise. Another agent session ran checks on
the host during A1. Four small relay frames (²) had bands of 29-52%, so a
second ABBA for those four frames replaces their rows. Allocations are per
parse from the allocation bench: typed on this source (equal to the #1924
ceilings), raw from one run with `parse_client_text_raw` in its place (not
checked in).

| Case | Fast path | Typed A1 / A2 | Raw B1 / B2 | Gain | Typed band | Alloc ops | Bytes |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `game_data_float_64_type_first` | yes | 568 ns / 583 ns | 425 ns / 404 ns | +28.0% | 2.7% | 6 → 2 | 1021 → 16 |
| `game_data_float_64_data_first` | no | 870 ns / 867 ns | 980 ns / 972 ns | -12.4% | 0.4% | 11 → 15 | 1917 → 2069 |
| `game_data_float_256_type_first` | yes | 1.88 µs / 1.92 µs | 1.19 µs / 1.18 µs | +37.6% | 1.8% | 15 → 2 | 2173 → 16 |
| `game_data_float_256_data_first` | no | 2.80 µs / 2.72 µs | 2.89 µs / 2.87 µs | -4.3% | 2.8% | 29 → 33 | 4221 → 4373 |
| `game_data_float_1024_type_first` | yes | 6.99 µs / 6.97 µs | 4.45 µs / 4.40 µs | +36.6% | 0.4% | 48 → 2 | 6909 → 16 |
| `game_data_float_1024_data_first` | no | 10.41 µs / 9.74 µs | 9.95 µs / 9.96 µs | +1.2% (noise) | 6.7% | 95 → 99 | 13693 → 13845 |
| `game_data_float_4096_type_first` | yes | 27.72 µs / 28.18 µs | 19.99 µs / 19.03 µs | +30.2% | 1.6% | 177 → 2 | 26237 → 16 |
| `game_data_float_4096_data_first` | no | 40.02 µs / 37.85 µs | 38.64 µs / 37.78 µs | +1.9% (noise) | 5.6% | 353 → 357 | 52349 → 52501 |
| `game_data_padding_64_type_first` | yes | 320 ns / 305 ns | 224 ns / 218 ns | +29.2% | 4.9% | 4 → 0 | 681 → 0 |
| `game_data_padding_64_data_first` | no | 399 ns / 382 ns | 490 ns / 466 ns | -22.5% | 4.3% | 6 → 10 | 1193 → 1345 |
| `game_data_padding_256_type_first` | yes | 359 ns / 349 ns | 294 ns / 280 ns | +19.0% | 2.7% | 4 → 0 | 873 → 0 |
| `game_data_padding_256_data_first` | no | 441 ns / 424 ns | 530 ns / 510 ns | -20.2% | 3.8% | 6 → 10 | 1385 → 1537 |
| `game_data_padding_1024_type_first` | yes | 561 ns / 538 ns | 543 ns / 534 ns | +2.0% (noise) | 4.1% | 4 → 0 | 1641 → 0 |
| `game_data_padding_1024_data_first` | no | 625 ns / 614 ns | 727 ns / 714 ns | -16.4% | 1.8% | 6 → 10 | 2153 → 2305 |
| `game_data_padding_4096_type_first` | yes | 1.27 µs / 1.24 µs | 1.48 µs / 1.46 µs | -16.6% | 2.4% | 4 → 0 | 4713 → 0 |
| `game_data_padding_4096_data_first` | no | 1.38 µs / 1.37 µs | 1.45 µs / 1.44 µs | -5.4% | 0.7% | 6 → 10 | 5225 → 5377 |
| `signal_sdp_offer` | yes | 2.17 µs / 2.07 µs | 3.14 µs / 3.01 µs | -44.8% | 4.8% | 12 → 9 | 9747 → 6016 |
| `v3_sample_01_Authenticate` | no | 499 ns / 482 ns | 593 ns / 581 ns | -19.7% | 3.3% | 7 → 11 | 153 → 299 |
| `v3_sample_02_RoomOperation` | no | 284 ns / 269 ns | 383 ns / 368 ns | -36.1% | 5.4% | 3 → 7 | 176 → 322 |
| `v3_sample_03_RoomOperation` | no | 429 ns / 374 ns | 478 ns / 463 ns | -17.2% | 13.8% | 3 → 7 | 176 → 322 |
| `v3_sample_04_RoomOperation` | no | 358 ns / 276 ns | 369 ns / 371 ns | -16.9% (noise) | 25.9% | 3 → 7 | 176 → 322 |
| `v3_sample_05_GameData` ² | yes | 351 ns / 366 ns | 303 ns / 348 ns | +9.1% | 4.1% | 5 → 2 | 1274 → 16 |
| `v3_sample_06_GameData` ² | yes | 234 ns / 235 ns | 164 ns / 191 ns | +24.3% | 0.5% | 3 → 0 | 646 → 0 |
| `v3_sample_07_Signal` ² | yes | 428 ns / 401 ns | 379 ns / 430 ns | +2.5% (noise) | 6.6% | 6 → 3 | 723 → 54 |
| `v3_sample_08_Signal` ² | yes | 332 ns / 310 ns | 241 ns / 269 ns | +20.5% | 6.8% | 3 → 0 | 696 → 0 |
| `v3_sample_09_TransportStatus` | no | 180 ns / 154 ns | 252 ns / 249 ns | -49.9% | 16.1% | 0 → 4 | 0 → 146 |
| `v3_sample_10_Authenticate` | no | 466 ns / 441 ns | 548 ns / 545 ns | -20.5% | 5.4% | 7 → 11 | 153 → 299 |
| `v3_sample_11_RoomOperation` | no | 288 ns / 292 ns | 374 ns / 373 ns | -28.6% | 1.5% | 3 → 7 | 176 → 322 |

Findings:

- **Numbers.** Float payloads take 28-38% less time on the fast path. The
  typed parse builds an `f64` for every number and grows each array; the
  fast path does neither. Allocations fall from 6-177 operations to 2
  (16 B) at every size.
- **Short strings.** 64 B and 256 B string payloads take 19-29% less time
  and allocate nothing. Small v3 relay frames gain 9-24%, except
  `v3_sample_07_Signal` (noise).
- **Long strings.** No gain at 1 KiB; 17% more time at 4 KiB. The fast
  path scans the payload three times. The typed parse scans it once and
  copies it.
- **Escaped strings.** The SDP offer takes 45% more time. The payload
  check decodes each escaped string (eight reallocations, as in the typed
  parse), and the two raw-value scans come on top.
- **Declined frames.** Each frame that the fast path declines costs about
  75-120 ns more, where the change is outside the noise, and four more
  allocations (146-152 B). The likely cause is the serde_json error that
  the declined parse builds and drops; this was not traced. Control
  messages take 17-50% more time, and `data`-first relay frames up to 23%
  more.

For part 5: a declined frame must cost close to nothing, for example by a
decline that builds no serde_json error. The payload check must not decode
escaped strings, or the gain on signaling is lost. The relay share of each
cell decides the net effect; part 6 measures it end to end.

Part 2b, 2026-12-08: cheap decline. `declines_early` reads the first key as
plain bytes before serde runs. It declines a frame that is not an object,
whose first key is `data`, or whose first key is `type` with a value that
is not a plain `"GameData"` or `"Signal"` string. Every other frame, such
as an escaped key or tag or an unknown first key, goes to the envelope
parse as before, so the fast path takes the same frames.

- Tests: a table test, and a proptest check that every early decline is a
  frame that the envelope parse also declines. Eight hand mutations of the
  check fail the tests.
- Allocations: each of the 15 declined corpus frames now allocates exactly
  what the typed parse allocates (four operations and 146-152 B less than
  in part 2). Fast-path frames do not change. A frame that the check
  cannot judge from plain bytes, such as an escaped key or tag or an
  unknown first key, still reaches the envelope parse. If that parse
  declines it, the frame still pays for the serde_json error.
- Time: two ABBA passes over the 15 declined frames, as in part 2, on a
  busy host (load average 1-6, another agent session). A declined frame
  now costs 0-25 ns more than the typed parse, down from 75-120 ns. In
  the first pass (an earlier form of the same check, with index
  arithmetic), 13 of the 15 frames were within the noise. In the second
  pass (the merged form, `add2eed6`), 9 frames were 11-25 ns (4-9%)
  slower, outside typed bands of 0.2-1.7%. A full ABBA (first form)
  showed no change for the fast-path frames beyond the noise.
- Method: `taskset -c 3 cargo bench --locked --bench client_message_parse
  --features allocation-tracking -- --warm-up-time 1 --measurement-time 4
  --noplot <filter>`, with the filter
  `client_message_parse(_raw)?/(v3_sample_(0[1-4]|09|10|11)|game_data_[a-z]+_[0-9]+_data_first)`
  for the declined frames. Arm A is `client_message_parse`, arm B is
  `client_message_parse_raw`, in the order A, B, B, A. Allocations come
  from the allocation bench with `parse_client_text_raw` in place of
  `parse_client_text` (one local run, not checked in). Raw Criterion
  output, the allocation CSV, and the first form of the check stay in
  the ignored `progress/` path (see Limits).
- Still open for part 5: escaped strings (the SDP offer) and 4 KiB strings.

Parts 3a and 3b, 2026-12-08: carrier. Part 3a reads the relay fields of
text game data through one accessor, `ServerMessage::text_game_data`.
Part 3b adds the hidden `ServerMessage::GameDataRaw`. It holds the payload
as a `Box<RawValue>` and goes on the wire as `GameData`, with the payload
bytes as received. The frame writer sizes the frame buffer from the
payload length. No production code makes it yet, so these parts have no
CPU measurement.

- Type: the plan named `Bytes`. `Box<RawValue>` writes the payload as
  received through serde with no extra code, and in serde_json 1.0.157
  `RawValue::to_owned` copies the text without a second check.
- Tests: for a payload in serde_json's own form, each text cohort, with
  and without the relay cache, gives the same frame and codec work as
  `GameData`. A payload with unsorted keys, spaces, and `1.50` comes out
  byte for byte, also through the socket projection. Three hand mutations
  of the raw arms fail the tests.

Part 4, 2026-12-08: raw egress. A `GameDataRaw` frame is now built without
serde: a fixed head with the sender id, the payload as received, and the
cohort suffix from `write_relay_frame_suffix`, with `String::push_str`
into a buffer of the exact length. It needs no `from_utf8` scan. A cohort
that derives its frame from its sibling's frame now also uses `push_str`,
for every carrier, so it also needs no `from_utf8` scan.

- Tests: the stamp gate, sibling derivation, cache reuse, codec work and
  value-shape tests now run for `GameData` and its `GameDataRaw` twin. A
  proptest checks that each raw frame, direct or derived, equals serde's
  form of the message, also for pretty payloads. Further tests pin the
  size limit at the exact frame length and the exact buffer capacity.
  Four hand mutations fail the tests.
- Fan-out bench: the new `v3_json_raw_text` scenario is `v3_json_text`
  with the payload as `GameDataRaw` text in serde_json's own form. Its
  wire digests are the same as those of `v3_json_text` in rooms of 2, 8
  and 16, and its ledger records no JSON encode.
- Allocations per relay: 3 operations and 1,243 B in a room of 2, against
  4 and 1,371 B for `GameData`; 5 operations and 1,739 B in rooms of 8
  and 16, against 5 and 1,843 B. The new ceilings use the same 256 B
  margin as `v3_json_text`.
- Time per 1,024 relays, ABBA, two runs per arm, one CPU, load average
  about 1.5. `GameData` is arm A and `GameDataRaw` is arm B.

  | Room | A (ms) | B (ms) | B against A |
  | --- | --- | --- | --- |
  | 2 | 1.844-1.874 | 1.028-1.077 | 43% less |
  | 8 | 6.234-6.605 | 5.516-5.679 | 13% less |
  | 16 | 12.126-12.774 | 11.289-12.511 | 4% less, in the noise |

  That is about 0.8 us less per relay in rooms of 2 and 8. The frame is
  built once per cohort, so the gain per delivery falls as the room
  grows.
- Method: `taskset -c 3 cargo bench --locked --bench
  relay_serialization_runtime --features allocation-tracking --
  --warm-up-time 1 --measurement-time 4 --noplot <filter>`, with the
  filters `relay_serialization/v3_json_text/` (A) and
  `relay_serialization/v3_json_raw_text/` (B), in the order A, B, B, A.
  Allocations come from `cargo bench --locked --bench
  relay_serialization_allocations --features allocation-tracking`. Raw
  Criterion output stays in the ignored `progress/` path (see Limits).

Part 5, 2026-12-08: ingress wiring. On a connection without token binding,
`parse_client_text_frame` tries `parse_raw_game_data` first. A `GameData`
frame that it takes becomes the hidden `ClientMessage::GameDataRaw` with an
owned copy of the payload as sent, and the relay sends it as
`ServerMessage::GameDataRaw` (part 4). Every other frame takes the typed
parse as before.

- Scope: `GameData` only. `parse_raw_game_data` declines a plain `Signal`
  tag before the envelope parse, so `Signal` keeps the typed parse and
  the SDP loss of part 2 is gone. Token-bound connections keep the typed
  parse, which checks the proof over the canonical message.
- Repeated keys: the Godot client refuses a frame whose JSON repeats a
  key (signal-fish-client-godot issue #92). The typed parse keeps the
  last value, so the relay never sent a repeated key. The payload check
  now declines a payload object that repeats a key after escape
  decoding, and the typed parse handles it as before. The check compares
  the first 8 keys of each object on the stack, so a typical payload
  allocates nothing for it. This differs from #1929 step 7, which named
  "verbatim" for the duplicate-key pin.
- Budgets: the JSON payload cap and the relay byte budgets charge the
  length as sent on the fast path, and the canonical length on the typed
  path. On the fast path that is the length that the relay sends.
- Wire: the payload reaches recipients byte for byte: key order,
  whitespace, and number spelling. Integer literals outside the
  `i64`/`u64` range and `-0` now relay as sent. Literals beyond the f64
  range are still refused.
- Tests: an end-to-end test sends unsorted keys, spaces, `1.50`, `2E0` and
  `-0.0` and checks the v3 and v2 frames byte for byte (it fails without
  the wiring), then checks that a repeated key arrives once. A unit test checks
  that token-bound frames keep the typed parse. Key-check tests cover
  objects of 0 to 20 keys with a repeat at every pair of positions, nested
  wide objects, and escaped keys; the property test has a second reading
  of repeated keys. Five hand mutations of the key check fail the tests.
  An independent review found that the first form of the key check let
  an empty object one level past the depth limit through the fast path.
  The object check now counts its level before the first key, and the
  depth tests put empty containers at the limit.
  The `tests/v3_wire_properties.rs` pins now go through the production
  parse.
- Allocation gate: `client_message_parse_allocations` now parses on the
  production path. The ceilings of the 10 fast-path frames fall to the
  measured values: string payloads from 4 operations to 1 (the copy; a
  256 B payload allocates 256 B, against 873 B), float payloads from
  6-177 operations to 3 (the copy and two 8 B stack buffers in
  serde_json's raw-value scans), `v3_sample_05_GameData` from 5 to 3 and
  `v3_sample_06_GameData` from 3 to 1. Other frames do not change.
- Time per parse, ABBA, two runs per arm, one CPU, load average 1.2-2.0.
  Arm A is the typed parse (`client_message_parse`), arm B the production
  path (`client_message_parse_raw`).

  | Case | A | B | B against A |
  | --- | --- | --- | --- |
  | `game_data_float_64_type_first` | 587-597 ns | 431-456 ns | 25% less |
  | `game_data_float_256_type_first` | 1.86-1.87 us | 1.19-1.23 us | 35% less |
  | `game_data_float_1024_type_first` | 6.87-6.91 us | 4.38-4.56 us | 35% less |
  | `game_data_float_4096_type_first` | 26.68-27.35 us | 18.43-19.71 us | 29% less |
  | `game_data_padding_64_type_first` | 313-338 ns | 251-260 ns | 22% less |
  | `game_data_padding_256_type_first` | 360-383 ns | 311-316 ns | 15% less |
  | `game_data_padding_1024_type_first` | 555-568 ns | 585-600 ns | 6% more |
  | `game_data_padding_4096_type_first` | 1.25-1.31 us | 1.58-1.62 us | 25% more |
  | `signal_sdp_offer` | 2.15-2.29 us | 2.10-2.13 us | in the noise |
  | `v3_sample_05_GameData` | 393-398 ns | 369-382 ns | 5% less |
  | `v3_sample_06_GameData` | 254-261 ns | 213-214 ns | 17% less |
  | `v3_sample_07_Signal` | 434-434 ns | 424-447 ns | in the noise |
  | `v3_sample_08_Signal` | 329-334 ns | 326-334 ns | in the noise |

- Still open: long strings. A 4 KiB string payload takes about 330 ns
  more. The fast path scans the payload three times, and two of the
  scans are in serde_json's raw-value path (the skip, and the check in
  `RawValue::from_borrowed`); the typed parse scans it once. The relay
  saves the encode of the same string on egress (part 4), so part 6
  decides the net effect end to end.
- Method: `taskset -c 3 cargo bench --locked --bench client_message_parse
  --features allocation-tracking -- --warm-up-time 1 --measurement-time 4
  --noplot <filter>`, with the filter
  `^client_message_parse(_raw)?/(game_data_[a-z]+_[0-9]+_type_first|v3_sample_0[5-8]_[A-Za-z]+|signal_sdp_offer)$`,
  in the order A, B, B, A. A first ABBA, before the keys moved to the
  stack, gave the same picture. Raw Criterion output stays in the
  ignored `progress/` path (see Limits).

Part 6, 2026-12-08: end-to-end measurement. Arm A is `53d8bea1`, `main`
before #1961 (typed JSON relay). Arm B is `13e00f6b`, `main` after #1969
(raw ingress and raw egress). Only #1929 PRs and #1963 (scripts only) lie
between them. Both are `--profile profiling --features tls` (server
SHA-256 `cd1ddceb...` and `aef025f2...`). A was built from a worktree into
its own target directory, and one runner binary from B's source drove
both arms; B was rebuilt with `tls` after the runner build. The method is
the one in #1928: a fresh server per run, CPU over the runner's lifetime
divided by all receipts, C2 and C4 on 2 server CPUs, C16 on CPUs 0-7
(the method exception of #1928). Seed 1, 2 s warm-up, 10 s window. One smoke run
per arm in C4 came first (both valid). Then the order was A B B A A B B A
A B, and each position ran C2, C4 and C16: 5 runs per arm per cell.

Commands. The builds:

```bash
git worktree add --detach ../m1929-a 53d8bea1
(cd ../m1929-a && CARGO_TARGET_DIR=../target-m1929-a \
  cargo build --locked --profile profiling --features tls --bin signal-fish-server)
git switch --detach 13e00f6b
cargo test --locked --profile profiling --test capacity_runner --no-run
cargo build --locked --profile profiling --features tls --bin signal-fish-server
```

The server uses `profile-config.json` and the launch of the "CPU Profiling"
recipe in `docs/development.md`, without perf, under `taskset -c 0-1` for C2
and C4 and `taskset -c 0-7` for C16. The runner is the `capacity_runner`
executable that `--no-run` prints, under `taskset -c 4-11` (C16: `8-11`),
with the cell environment of the #1925 block above plus
`CAPACITY_RUNNER_WARMUP_SECS=2 CAPACITY_RUNNER_DURATION_SECS=10
CAPACITY_RUNNER_ENDPOINT=ws://127.0.0.1:3536`. Each run calls it with
`--include-ignored --nocapture --exact
a_standalone_env_configured_run_writes_artifacts_and_replays`. CPU is the
change in `utime + stime` (fields 14 and 15 of `/proc/$PID/stat`) over the
runner's lifetime, divided by `totals.receipts` in the runner's
`summary.json`.

These targets were registered before the first build. #1929's Green asks
that "the end-to-end gain meets the #1921 rules on C2 and C4", and the
rule of #1921 for a code-only change is a median gain of at least 3%,
outside the noise band.

- C2 and C4: B's median CPU per receipt at least 3% below A's median and
  below A's minimum;
- C2 and C4: every run valid (exact delivery);
- C16 and the secondary measures: reported, no target.

Median of 5 runs (min-max). CPU in us per receipt equals CPU seconds per 1M
receipts. Each column is its own median. Socket writes are per window
receipt.

| Cell | Arm | CPU | User | System | Context switches | Socket writes | p99 latency (ms) |
| --- | --- | --- | --- | --- | --- | --- | --- |
| C2 | A | 33.4 (32.0-34.8) | 12.6 | 20.5 (20.1-22.2) | 0.076 | 1.001 | 4.12 (3.97-4.22) |
| C2 | B | 35.0 (32.9-35.4) | 11.8 | 23.0 (21.8-23.4) | 0.080 | 1.001 | 4.21 (4.12-4.42) |
| C4 | A | 18.4 (18.0-19.0) | 7.7 | 11.1 (10.4-11.4) | 0.050 (0.047-0.058) | 0.832 | 4.16 (4.14-4.34) |
| C4 | B | 17.5 (17.2-17.9) | 6.3 | 11.4 (11.2-12.2) | 0.030 (0.030-0.031) | 0.835 | 4.12 (4.01-4.36) |
| C16 | A | 13.2 (13.2-13.5) | 4.6 | 8.6 (8.4-8.7) | 0.077 | 0.561 | 3.22 (2.88-3.57) |
| C16 | B | 13.1 (12.8-13.4) | 4.7 | 8.5 (8.3-8.7) | 0.070 | 0.559 | 3.27 (2.91-3.64) |

- C4 passes. CPU fell 4.5%, and B's median is below A's minimum. User
  time fell 18.1%, below A's minimum; system time is inside A's range.
  Context switches fell 39%. All 10 runs were valid.
- C2 misses. CPU rose 4.6%, and B's median is 0.14 us above A's maximum.
  User time fell 6.6%, below A's minimum, but system time rose 12.2%,
  above A's maximum. Socket reads and writes per receipt are the same in
  both arms (1.001). All 10 runs were valid.
- C16 (reported only): CPU fell 0.8%. B's median is 0.04 us below A's
  minimum, so it is outside the noise band by this ledger's definition.
- As registered, #1929's Green fails on C2. The decision goes to the
  owner.
- Decision, 2026-12-08: the owner accepted #1929 on C4, the cell where
  serde_json was 10.4% of CPU. The C2 miss stands as measured; over both
  C2 matrices, C2 shows no change beyond the noise. The raw relay stays.
- Reopen condition: #1939 runs the same A/B in C2 and C4 on c6g.large
  (`13e00f6b` against `53d8bea1`, 5 runs per arm, ABBA). If B's median
  CPU per receipt in C2 is above A's range there, reopen #1929.

Extra evidence, collected after the registered result and not part of the
rule:

- A C2-only replication in the same order (5 runs per arm, all valid):
  CPU fell 5.5%, and B's median (33.15) is below A's minimum (33.98).
  User time fell 13.8%, and system time is inside the noise (-1.2%).
- Both C2 matrices together (10 runs per arm): CPU 34.12 (32.04-35.23)
  for A and 33.98 (32.04-35.37) for B, a 0.4% fall inside A's range. User
  time fell 10.4%, and system time rose 3.9%, inside A's range. On this
  host, C2 system time moves by about 8% between matrices: A's median was
  20.5 us in the first and 22.2 us in the second.
- One `strace -c` run per arm in C2 slowed the server several times, so
  those runs are not valid measurements (16,227 and 26,771 receipts of
  72,100). They do not explain the system-time rise of the first matrix.
- Not measured here: saturation, the AWS hosts (#1939), and nginx
  (signal-fish-cloud#1320).
- The runs, the build logs, the scripts and the analysis are kept locally
  under `progress/20261208-1929-part6/`, which is gitignored.

### #1930 SIMD JSON bake-off

Rejected: below threshold (#1926). serde_json decode is at most 4.5% of
server CPU in every cell, inlined frames included. A new dependency needs a
gain of 5% or more. Reopen if #1939 measures decode at 5% or more on
Graviton.

Reopened, 2026-12-09. The #1939 issue's rule says "in any cell", and the
owner chose that text over "on Graviton". In #1939 window 2, decode is
6.4% of server CPU in c6i.large C4 (one profile, 1,038 samples). On
c6g.large it is at most 4.9%.

Steps 1-3 on local aarch64, 2026-12-12. The `json-bakeoff` feature adds
sonic-rs 0.5.12 and simd-json 0.19.0 for two benches only:
`json_parser_bakeoff` (Criterion) and `json_parser_bakeoff_allocations`.
Both use the frozen #1924 corpus, and production code does not change.

- Typed arms decode a `ClientMessage` with its `Value` payload:
  `serde_json` (production), `sonic_rs` (`from_str`), `simd_json`
  (`serde::from_slice` on a fresh copy of the frame; the server's frame is
  shared and immutable, and simd-json parses in place) and
  `simd_json_reuse` (the copy and the parse buffers kept between parses).
- Relay arms decode the production path of a connection without token
  binding: `serde_json` (production; three scans of the payload) and
  `sonic_rs`, which runs the same early decline and the same payload check
  through sonic-rs (`raw_relay::bakeoff`). sonic-rs checks the payload
  syntax while it skips it into a `LazyValue`, so it scans the payload
  twice.
- Before they measure, both benches check every arm on all 28 frames.
  Typed messages must re-encode to the bytes of the serde_json message, the
  relay payloads must match, and every arm must return the tag and size of
  production. All arms passed. This check covers only the corpus; parity
  on invalid input is the job of the step 4 differential fuzz target.

Host and method: the #1924 host (Qualcomm Oryon-1, not Neoverse), Rust
1.94.0, the `bench` profile, serde_json 1.0.157. Source: `a6945ecc` plus
this slice. Two full Criterion passes, each pinned to CPU 3 with `taskset`
(`--warm-up-time 1 --measurement-time 4 --noplot`). The tables give the
mean of the two middle estimates. The median difference between the
passes is 3.4%. Allocation counts are per parse and repeat exactly.
Raw output stays in the ignored `progress/` path.

`json_bakeoff_typed`, time per parse (ratio to serde_json):

| Case | `serde_json` | `sonic_rs` | `simd_json` | `simd_json_reuse` |
| --- | --- | --- | --- | --- |
| `game_data_float_64_type_first` | 546 ns | 499 ns (0.91) | 675 ns (1.24) | 520 ns (0.95) |
| `game_data_float_256_type_first` (C4 shape) | 1.69 µs | 1.65 µs (0.97) | 1.88 µs (1.11) | 1.61 µs (0.96) |
| `game_data_float_1024_type_first` | 6.23 µs | 6.44 µs (1.03) | 6.25 µs (1.00) | 5.98 µs (0.96) |
| `game_data_float_4096_type_first` | 25.10 µs | 26.31 µs (1.05) | 24.00 µs (0.96) | 23.91 µs (0.95) |
| `game_data_padding_64_type_first` | 309 ns | 274 ns (0.89) | 418 ns (1.35) | 254 ns (0.82) |
| `game_data_padding_256_type_first` | 335 ns | 293 ns (0.87) | 561 ns (1.67) | 300 ns (0.90) |
| `game_data_padding_1024_type_first` | 516 ns | 454 ns (0.88) | 824 ns (1.60) | 549 ns (1.06) |
| `game_data_padding_4096_type_first` | 1.34 µs | 1.17 µs (0.87) | 1.78 µs (1.32) | 1.53 µs (1.14) |
| `game_data_float_256_data_first` | 2.51 µs | 2.50 µs (1.00) | 2.66 µs (1.06) | 2.51 µs (1.00) |
| `signal_sdp_offer` | 2.16 µs | 2.08 µs (0.96) | 2.31 µs (1.07) | 2.04 µs (0.94) |
| `v3_sample_01_Authenticate` | 457 ns | 373 ns (0.82) | 702 ns (1.53) | 422 ns (0.92) |

`json_bakeoff_relay`, time per parse (ratio to serde_json):

| Case | `serde_json` | `sonic_rs` |
| --- | --- | --- |
| `game_data_float_64_type_first` | 425 ns | 349 ns (0.82) |
| `game_data_float_256_type_first` (C4 shape) | 1.15 µs | 925 ns (0.81) |
| `game_data_float_1024_type_first` | 4.33 µs | 3.44 µs (0.79) |
| `game_data_float_4096_type_first` | 18.86 µs | 14.84 µs (0.79) |
| `game_data_padding_64_type_first` | 293 ns | 252 ns (0.86) |
| `game_data_padding_256_type_first` | 306 ns | 249 ns (0.81) |
| `game_data_padding_1024_type_first` | 571 ns | 359 ns (0.63) |
| `game_data_padding_4096_type_first` | 1.50 µs | 854 ns (0.57) |
| `game_data_float_256_data_first` | 2.67 µs | 2.61 µs (0.98) |
| `signal_sdp_offer` | 2.11 µs | 2.06 µs (0.97) |
| `v3_sample_01_Authenticate` | 468 ns | 382 ns (0.82) |

Allocation operations / bytes per parse, `game_data_float_256_type_first`:

| Path | `serde_json` | `sonic_rs` | `simd_json` | `simd_json_reuse` |
| --- | --- | --- | --- | --- |
| typed | 15 / 2173 | 15 / 2173 | 25 / 7993 | 16 / 4309 |
| relay | 3 / 272 | 2 / 264 | - | - |

Result:

- On the relay path, which carries every C4 frame, sonic-rs takes 0.81
  of serde_json's time for the C4 frame shape (0.79-0.82 on the float
  frames, 0.57-0.86 on string padding). It makes one allocation less.
- On the typed path, sonic-rs is within 0.82-1.05 of serde_json. Building
  the `Value` tree dominates.
- simd-json with a fresh frame copy is slower than serde_json on 9 of these
  11 frames and faster only on the 4 KiB float frame (0.96). It allocates
  3.7 times the bytes for the C4 shape. With
  reused buffers it is within 0.82-1.14 and still allocates twice the bytes.

A projection, not a decision rule: a 19% cheaper decode on 6.4% of server
CPU (c6i.large C4, the largest decode share measured) saves about 1.2% of
server CPU. On c6g.large C4 (4.9%) it saves about 0.9%. The #1921 rule for
a new dependency needs a gain of 5% or more in one aarch64 cell. Step 2
still needs c6g.large and x86-64, with the default target and with
`-C target-cpu=x86-64-v3`, which needs AWS.

Step 2 on AWS, 2026-12-12, in the v0.16.0 window (with #1931 part 4).
Both benches are from tag v0.16.0 (`94884a66`) with `--features
json-bakeoff`, built locally: aarch64 natively, x86-64 cross-built with the
default target and with `-C target-cpu=x86-64-v3`. The v3 binary has BMI2
instructions, which the default build does not. The method is the method
of steps 1-3: two full Criterion passes per binary, pinned to CPU 1, then
the allocation bench. The aarch64 benches ran on the c6g.large
(Neoverse-N1) and the x86-64 benches on the c6i.large (Xeon 8375C), each
while its host was not being measured. Every pass and every allocation run
exited 0. The median difference between the passes is 0.6% (c6g.large,
c6i.large default) and 1.3% (c6i.large v3).

Ratio of time per parse to `serde_json` (the mean of the two middle
estimates). "All 28 frames" gives the range, and how many frames are
slower than `serde_json`:

| Host | Frame | typed `sonic_rs` | typed `simd_json` | typed `simd_json_reuse` | relay `sonic_rs` |
| --- | --- | --- | --- | --- | --- |
| c6g.large | C4 shape | 0.95 | 1.08 | 0.97 | 0.81 |
| c6g.large | C16 shape | 1.04 | 1.88 | 1.33 | 0.81 |
| c6g.large | all 28 frames | 0.86-1.11 (3) | 0.96-2.19 (24) | 0.82-1.57 (14) | 0.70-1.03 (3) |
| c6i.large default | C4 shape | 1.01 | 1.22 | 1.11 | 0.80 |
| c6i.large default | C16 shape | 0.96 | 1.58 | 1.08 | 0.60 |
| c6i.large default | all 28 frames | 0.84-1.05 (12) | 0.94-2.14 (27) | 0.76-1.23 (18) | 0.46-1.05 (8) |
| c6i.large v3 | C4 shape | 1.02 | 1.24 | 1.11 | 0.92 |
| c6i.large v3 | C16 shape | 0.91 | 1.60 | 1.05 | 0.61 |
| c6i.large v3 | all 28 frames | 0.79-1.09 (12) | 0.95-2.19 (27) | 0.75-1.23 (19) | 0.40-1.18 (8) |

The C4 shape is `game_data_float_256_type_first` and the C16 shape is
`game_data_padding_1024_type_first`. `serde_json` takes 2.56 us (c6g),
1.46 us (c6i default) and 1.44 us (c6i v3) on the C4 shape's relay path.

- Allocations for the C4 shape are the local counts on all three binaries
  (typed 15 / 2173 for `serde_json` and `sonic_rs`, 25 / 7993 for
  `simd_json`; relay 3 / 272 and 2 / 264). The two x86-64 binaries give
  the same counts on all frames. On aarch64, `sonic_rs` makes one more
  reallocation on two `Signal` frames.
- On the relay path, which carries every game frame, `sonic_rs` takes
  0.80-0.81 of `serde_json`'s time for the C4 shape, as on the local host
  (0.81), except with `x86-64-v3` (0.92).
- simd-json with a fresh frame copy is slower than `serde_json` on 24-27
  of 28 frames, and with reused buffers on 14-19.

The bound, decode share x (1 - relay ratio of `sonic_rs`), with the #1939
window 2 decode shares. It is evidence, not a decision rule:

| Host | C4 share | C4 bound | C16 share | C16 bound |
| --- | --- | --- | --- | --- |
| c6g.large | 4.9% | 0.93% | 1.3% | 0.24% |
| c6i.large default | 6.4% | 1.29% | 2.8% | 1.12% |
| c6i.large v3 | 6.4% | 0.53% | 2.8% | 1.10% |

The largest bound is 1.29% of server CPU, and 0.93% on aarch64. The #1921
rule for a new dependency needs a gain of 5% or more in one aarch64 cell.
As registered, the decision stays with the owner, because the bound is not
a registered rule. The output is kept under the ignored
`progress/20261212-v0160-aws/` path.

Decision, 2026-12-12: the owner did not take the bound as the decision,
and chose an end-to-end measurement. sonic-rs replaces the relay decode
behind a cargo feature, and an AWS ABBA measures server CPU per receipt
against the same source without the feature.

End-to-end on AWS, 2026-12-12 (window 6, registered in #1930 before the
run). PR #2007 holds the relayed payload as checked JSON text that
serializes as `RawValue` does, because serde_json makes a `Box<RawValue>`
only after its own scan. Its `relay-sonic` feature reads the fast
`GameData` parse with sonic-rs, with the same rules and payload check.

- Arms: A (`--features tls`) and B (`--features tls,relay-sonic`), both
  built from PR #2007 head `08039972` with the release command minus PGO.
  aarch64 sha256: A `c87dd0ac`, B `dbe7551f`; x86-64: A `bdeae4a8`, B
  `d9afde2f`. Only B contains sonic-rs.
- Method: #1931 part 2's. A c6g.2xlarge generator drives a c6g.large and a
  c6i.large in us-west-1a. Each host runs C2 and C4 at seed 1, in the
  order A B B A A B B A A B: 5 runs per arm and cell.
- Rule: on the c6g.large, B passes a cell when its median CPU per receipt
  is at least 5% below A's median and below A's minimum, with every run
  valid. B must pass C2 or C4 there and not regress on the c6i.large
  (median above A's maximum).

Server CPU in us per receipt, median (min-max) of 5 runs. All 40 runs are
valid:

| Host | Cell | A | B | B vs A |
| --- | --- | --- | --- | --- |
| c6g.large | C2 | 41.33 (40.22-42.30) | 42.16 (40.50-44.38) | +2.0% |
| c6g.large | C4 | 23.64 (22.72-24.38) | 23.45 (22.99-24.65) | -0.8% |
| c6i.large | C2 | 25.10 (24.83-25.80) | 25.66 (25.10-25.80) | +2.2% |
| c6i.large | C4 | 15.70 (15.42-16.07) | 15.14 (14.87-15.42) | -3.5% |

- B passes neither cell on the c6g.large: no median is 5% lower, and no
  median is below A's minimum. B does not regress on the c6i.large.
- p99 latency is the same within each cell: 3.38-3.62 ms on the
  c6g.large and 2.60-3.12 ms on the c6i.large.
- The result agrees with the step 2 bound (at most 1.29% of server CPU),
  which is smaller than the run-to-run spread.
- Decision, 2026-12-12: #1930 is rejected under the registered rule, and
  serde_json stays. PR #2007 closed unmerged; its branch
  `exp/1930-sonic-relay` keeps the code. The output is kept under the
  ignored `progress/20261212-1930-e2e/` path.

### #1931 tuned builds

Part 1, 2026-12-08: local aarch64 measurement. All arms build `b3632b43`
with the Dockerfile's flags (`cargo build --locked --release --features
tls --bin signal-fish-server`), each in its own target directory. The host
is a Qualcomm Oryon-1, not the Neoverse-N1 of production.

- A: the baseline.
- B: `RUSTFLAGS="-C target-cpu=neoverse-n1"`. Atomics are inline LSE
  instructions (18,398 in the binary; A has 27, all inside the outline
  helpers).
- C: PGO, built by hand with the steps that `cargo pgo` wraps:
  `-Cprofile-generate`, one training run each of C2, C4 and C16 at seed 2,
  `llvm-profdata merge` (rustup `llvm-tools-preview`, toolchain 1.94.0),
  then `-Cprofile-use`.
- D: B plus C.

Commands. `PROFDATA` is `llvm-profdata` from rustup's
`llvm-tools-preview` for toolchain 1.94.0. Each arm builds with its own
`CARGO_TARGET_DIR`:

```bash
build() { RUSTFLAGS="$2" CARGO_TARGET_DIR="../target-1931-$1" \
  cargo build --locked --release --features tls --bin signal-fish-server; }
N1="-C target-cpu=neoverse-n1"
build a ""
build b "$N1"
build cgen "-Cprofile-generate=$PGO/c-raw"
build dgen "$N1 -Cprofile-generate=$PGO/d-raw"
# Train each instrumented server: one run each of C2, C4 and C16 at
# CAPACITY_RUNNER_SEED=2, stopped with SIGTERM so it writes its profile.
"$PROFDATA" merge -o "$PGO/c.profdata" "$PGO/c-raw"
"$PROFDATA" merge -o "$PGO/d.profdata" "$PGO/d-raw"
build c "-Cprofile-use=$PGO/c.profdata"
build d "$N1 -Cprofile-use=$PGO/d.profdata"
```

The server launch and the runner call are the ones in #1929 part 6.

The order was A B C D D C B A A B C D D C B A A B C D, and each position
ran C4, then C16, at seed 1: 5 runs per arm per cell. The cells, the CPU
pinning and the CPU measure are the ones in #1929 part 6. One runner
binary drove all arms.

These targets were registered on #1931 before the first build. Under
the #1921 rule for a build variant, an arm is a local candidate when, in C4
or C16, its median CPU per receipt is at least 5% below A's median and
below A's minimum, and every run is valid. The final decision for each
arm needs c6g.large (step 1), and an accepted variant also needs the
amd64 check (step 2).

Median of 5 runs (min-max). CPU in us per receipt.

| Cell | Arm | CPU | User | System | Context switches | p99 latency (ms) |
| --- | --- | --- | --- | --- | --- | --- |
| C4 | A | 15.1 (14.9-15.5) | 5.4 | 9.8 | 0.037 | 3.48 (3.32-3.66) |
| C4 | B | 15.0 (14.2-15.7) | 5.4 | 9.5 | 0.035 | 3.43 (3.28-3.51) |
| C4 | C | 13.4 (13.1-13.7) | 4.3 | 9.1 | 0.034 | 3.21 (3.19-3.29) |
| C4 | D | 13.5 (13.0-15.1) | 4.3 | 9.4 | 0.035 | 3.34 (3.14-3.93) |
| C16 | A | 12.8 (12.4-12.9) | 4.4 | 8.3 | 0.076 | 3.18 (3.15-3.57) |
| C16 | B | 12.7 (12.5-12.9) | 4.2 | 8.5 | 0.076 | 3.15 (2.84-3.56) |
| C16 | C | 11.8 (11.6-12.0) | 3.6 | 8.2 | 0.054 | 3.11 (2.65-3.40) |
| C16 | D | 11.7 (11.0-11.8) | 3.5 | 8.2 | 0.056 | 3.21 (3.10-3.40) |

- B is below the threshold on this host: CPU fell 0.6% in C4 and 0.5% in
  C16, inside A's range. Oryon may run the outline-atomic helpers more
  cheaply than Neoverse-N1, so c6g.large decides B.
- C is a local candidate. CPU fell 11.0% in C4 and 7.8% in C16, and both
  medians are below A's minimum. User time fell 19.0% and 16.9%.
- D is a local candidate. CPU fell 10.4% in C4 and 8.8% in C16, and both
  medians are below A's minimum. It is not better than C beyond the noise.
- With PGO (C and D), context switches per receipt in C16 fell by 26-29%.
- All 40 runs were valid.
- Limits: the training cells are the measured cells (other seed), so the
  gain is likely an upper bound for other traffic. The profiles also hold
  the build scripts that ran during the instrumented build. A PGO
  profile is specific to its source and target, so a release must
  regenerate it.
- C needs no CPU feature beyond the generic target, so it could also
  serve the generic image. That choice, and the release work of step 4,
  wait for the c6g.large and c6i.large results.
- The runs, the build logs, the scripts and the analysis are kept locally
  under `progress/20261208-1931-local/`, which is gitignored.

Part 2, 2026-12-09: steps 1 and 2 on AWS (#1939 window 4).

- Hosts and method: as in "#1939 AWS confirmation of #1926", with C16 at
  250/s. The generator was a c6g.2xlarge, and the servers were a
  c6g.large (Neoverse-N1) and a c6i.large (Xeon Platinum 8375C), with
  Ubuntu 24.04, kernel 7.0.0-1021-aws and glibc 2.39.
- c6g.large: the four part 1 binaries, unchanged (A `477cf4de`, B
  `3a4a5553`, C `9b94cfe0`, D `d33850fb`). Their PGO profile came from
  the local Oryon host.
- c6i.large: four amd64 arms from `b3632b43`: A', B'
  (`-C target-cpu=x86-64-v3`), C' (PGO) and D' (B' plus C'). Their PGO
  training ran on the c6i.large: each instrumented build ran C2, C4 and
  C16 at seed 2.
- The order on each host was A B C D D C B A A B C D D C B A A B C D, and
  each position ran C4, then C16. All 80 runs and the 6 training runs
  were valid. Steal time was 0-1 tick per run.

The amd64 builds, cross-built on the local aarch64 host:

```bash
# llvm-profdata from rustup's llvm-tools-preview, toolchain 1.94.0.
PROFDATA="$(rustc --print sysroot)/lib/rustlib/aarch64-unknown-linux-gnu/bin/llvm-profdata"
PGO=$HOME/pgo-1931-amd64
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS= \
  CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
  AR_x86_64_unknown_linux_gnu=x86_64-linux-gnu-ar
build() { RUSTFLAGS="$2" CARGO_TARGET_DIR="../target-1931-amd64-$1" \
  cargo build --locked --release --target x86_64-unknown-linux-gnu \
  --features tls --bin signal-fish-server; }
V3="-C target-cpu=x86-64-v3"
build a ""
build b "$V3"
build cgen "-Cprofile-generate=/tmp/pgo-1931"
build dgen "$V3 -Cprofile-generate=/tmp/pgo-1931"
# On the c6i.large, each instrumented server runs once for each of C2, C4
# and C16 at CAPACITY_RUNNER_SEED=2, and stops with SIGTERM:
#   LLVM_PROFILE_FILE="$HOME/pgo/<arm>-%p.profraw" ./signal-fish-server
# Then copy the profiles to the build host:
mkdir -p "$PGO" && ssh ubuntu@"$C6I" 'tar -C pgo -cf - .' | tar -C "$PGO" -xf -
"$PROFDATA" merge -o "$PGO/c.profdata" "$PGO"/cgen-*.profraw
"$PROFDATA" merge -o "$PGO/d.profdata" "$PGO"/dgen-*.profraw
build c "-Cprofile-use=$PGO/c.profdata"
build d "$V3 -Cprofile-use=$PGO/d.profdata"
```

Median of 5 runs (min-max). CPU in us per receipt.

| Host | Cell | Arm | CPU | User | System | p99 latency (ms) |
| --- | --- | --- | --- | --- | --- | --- |
| c6g | C4 | A | 24.1 (22.6-28.2) | 13.9 | 11.5 | 3.59 |
| c6g | C4 | B | 23.5 (22.4-28.4) | 14.5 | 10.3 | 3.63 |
| c6g | C4 | C | 18.9 (17.2-22.3) | 10.0 | 8.0 | 3.11 |
| c6g | C4 | D | 18.1 (17.5-21.7) | 9.9 | 9.1 | 3.04 |
| c6g | C16 | A | 8.8 (8.4-18.8) | 4.9 | 4.0 | 12.8 |
| c6g | C16 | B | 8.7 (7.8-17.8) | 4.9 | 3.8 | 5.75 |
| c6g | C16 | C | 6.6 (5.6-7.5) | 3.5 | 3.0 | 3.33 |
| c6g | C16 | D | 6.7 (5.8-6.9) | 3.4 | 3.3 | 3.16 |
| c6i | C4 | A' | 17.5 (16.7-17.8) | 10.5 | 6.4 | 3.19 |
| c6i | C4 | B' | 17.5 (17.2-17.6) | 11.0 | 6.4 | 3.24 |
| c6i | C4 | C' | 15.0 (14.2-15.0) | 8.4 | 6.6 | 3.15 |
| c6i | C4 | D' | 14.7 (14.2-14.9) | 8.5 | 6.0 | 3.10 |
| c6i | C16 | A' | 4.8 (4.8-5.1) | 2.6 | 2.2 | 2.75 |
| c6i | C16 | B' | 4.7 (4.7-5.2) | 2.6 | 2.1 | 2.96 |
| c6i | C16 | C' | 4.0 (3.8-4.4) | 2.0 | 2.0 | 2.70 |
| c6i | C16 | D' | 4.2 (4.0-4.3) | 2.0 | 2.1 | 2.67 |

- The rule, as registered: C and D pass on aarch64, in both cells, below
  A's minimum, and they pass the amd64 check. B fails on aarch64: -2.7%
  (C4) and -0.9% (C16), inside A's range.
- B inlines the atomics. Window 2 put locks and atomics at 13-15% of
  server CPU on c6g.large, but inlining them saved at most 2.7%.
- On c6g.large, PGO cut CPU by 21.5% (C4) and 25.2% (C16), more than on
  the local host (11.0% and 7.8%), with a profile trained on the local
  host.
- On c6i.large, PGO trained there cut CPU by 14.3% (C4) and 18.3% (C16),
  below A's minimum. `x86-64-v3` alone (B') stays inside the noise
  (+0.5% and -2.4%).
- D is not better than C beyond the noise on either host.
- Drift on c6g.large: positions 15-20 ran about 20% slower in C4 for
  every arm. In C16, A and B fell behind in four runs (positions 7 and
  15-17: p99 96 ms to 1.7 s, and about twice the usual CPU per receipt).
  C and D never did. The ABBA order spreads the drift over the arms.
- Decision, 2026-12-09: the owner accepted C, PGO in the generic image for
  both architectures. B is rejected (inside the noise), and so is D (no
  gain over C, and it needs a tuned tag). Step 4 follows for C:
  per-architecture training in the release build, a stored profile, and a
  regeneration rule. The CPU check and the cloud tag pin of step 4 are
  for a tuned tag, so C does not need them.
- Limits: the training cells are the measured cells (other seed), so the
  gains are likely upper bounds for other traffic.
- Cost: three hosts for 40 minutes, about $0.35. All tagged resources were
  deleted. The runs and scripts are kept locally under
  `progress/20261209-1931-aws/`, which is gitignored.

Part 4, 2026-12-12: the released PGO binary on AWS (registered before any
run). v0.16.0 (`94884a66`) is the first release built with PGO: its
binaries use profiles that the release run trained per architecture with
`scripts/pgo-train.sh`.

- A: a generic build of the same tag, with the release command minus PGO
  (`cargo build --release --locked --features tls --target <triple>`),
  linked with the default `cc` and GNU ld, as on the release runners.
  aarch64 built natively and x86-64 cross-built on the local host.
- B: the released binary from `signal-fish-server-v0.16.0-<triple>.tar.gz`,
  with its `.sha256` checked.
- Hosts and method: part 2's. The generator was a c6g.2xlarge, and the
  servers a c6g.large and a c6i.large, in us-west-1a (Ubuntu 24.04, kernel
  7.0.0-1021-aws). `run-cell.sh` was unchanged. C4, and C16 at 250/s, seed
  1. The order was A B B A A B B A A B on each host, and each position ran
  C4, then C16.
- All 40 runs were valid. Steal time was 0-1 tick per run. The #1930
  benches ran only on the host that was not being measured.

Median of 5 runs (min-max). CPU in us per receipt.

| Host | Cell | Arm | CPU | User | System | p99 latency (ms) |
| --- | --- | --- | --- | --- | --- | --- |
| c6g | C4 | A | 25.5 (24.8-26.5) | 16.3 | 9.2 | 3.78 |
| c6g | C4 | B | 20.8 (19.0-21.2) | 11.5 | 9.3 | 3.18 |
| c6g | C16 | A | 14.9 (9.0-17.0) | 7.7 | 7.2 | 286 |
| c6g | C16 | B | 6.5 (5.7-7.2) | 3.4 | 3.2 | 3.47 |
| c6i | C4 | A | 16.3 (16.2-17.0) | 10.4 | 6.0 | 3.21 |
| c6i | C4 | B | 13.9 (13.8-14.1) | 8.1 | 5.9 | 3.05 |
| c6i | C16 | A | 4.8 (4.8-5.4) | 2.6 | 2.2 | 2.88 |
| c6i | C16 | B | 4.1 (3.9-4.4) | 2.0 | 2.1 | 2.80 |

- The rule, as registered, holds in both cells on both hosts, below A's
  minimum: -18.5% (c6g C4), -56.2% (c6g C16), -15.3% (c6i C4) and -15.5%
  (c6i C16). Part 4 is green.
- c6g C16: A fell behind in 4 of 5 runs (p99 84-488 ms), and B in none.
  CPU per receipt grows when the server falls behind, so -56.2% overstates
  the gain. Against A's best run (9.0 us, p99 9.8 ms), B's median is 27%
  lower.
- The release-trained profiles give gains close to those of part 2's
  hand-trained arm C (c6g -21.5% and -25.2%, c6i -14.3% and -18.3%, in
  another window).
- Decision: #1931 is complete. Arm C ships in every release from v0.16.0:
  the profiles are trained in the release run and attached to the release
  as `.profdata` assets, and the build commands are in
  `docs/development.md`.
- Cost: the window ran the generator and the t4g.micro for 1 h 35 min and
  the two servers for 1 h 21 min, about $0.80 in all, with the #1930
  benches and the signal-fish-cloud#1329 capacity check. All tagged
  resources were deleted. The runs and scripts are kept locally under
  `progress/20261212-v0160-aws/`, which is gitignored.

### signal-fish-cloud#1320 nginx CPU on the origin

Step 1, 2026-12-08: local measurement. Server `b3632b43` (release,
`--features tls`) on the #1926 profile config, cells C4 and C16, seed 1.

- Topology A, the production shape: runner, TLS relay, nginx with TLS,
  then the server on plain port 3536.
- Topology B: runner, TLS relay, then the server with built-in TLS
  (rustls).
- The TLS relay is `socat`. The capacity runner cannot dial `wss://`
  (its `tokio-tungstenite` has no TLS feature), so `socat` on the
  runner's CPUs carries its `ws://` over TLS. The relay is not measured.
- nginx is the cloud repository's local compose pin
  (`public.ecr.aws/nginx/nginx:1.28.0`). It uses the stock `nginx.conf`
  and the production server block from
  `scripts/regional-origin-bootstrap.sh`, changed as follows:
  - it listens on 8443 with TLS only;
  - it has no origin-header gate;
  - it uses a self-signed ECDSA P-256 certificate;
  - it adds one `location = /metrics/prom`, which the runner scrapes;
  - `worker_processes` equals the CPUs it may use (registration
    amendment: `auto` counted the Docker VM's 12 CPUs).
- nginx runs in a container that joins the server's network namespace.
  Its CPU is the change in the container's `cpu.stat` `usage_usec`. Server CPU
  comes from `/proc`. Both are measured over the runner's lifetime and
  divided by all receipts.
- In C4, nginx and the server share CPUs 0-1, as on the 2-vCPU origin.
  C16 uses CPUs 0-7 (the #1928 exception). The order was A B B A A B B A
  A B, and each position ran C4, then C16.

Commands. The server is the #1931 arm A binary, launched as in #1929
part 6 (`profile-config.json`, `taskset`). Topology B adds
`SIGNAL_FISH__SECURITY__TRANSPORT__TLS__ENABLED=true` and the
`..._CERTIFICATE_PATH` and `..._PRIVATE_KEY_PATH` of the certificate below.
The nginx server block is the one in signal-fish-cloud `41441e5`
(`scripts/regional-origin-bootstrap.sh`, the `default.conf` heredoc),
with these changes:

```nginx
# The first two lines replace "listen 80 default_server;" and
# "listen 443 ssl default_server;".
listen 8443 ssl default_server;
ssl_certificate /etc/nginx/tls/origin.crt;
ssl_certificate_key /etc/nginx/tls/origin.key;
# The "if ($origin_request_authorized != 1)" line and its map are removed.
location = /metrics/prom { proxy_pass http://127.0.0.1:3536; }
```

```bash
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -days 30 -subj "/CN=localhost" \
  -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" \
  -keyout tls/origin.key -out tls/origin.crt
# Topology A, per run. CPUS is 0-1 (C4) or 0-7 (C16); N is 2 or 8.
# The server ran inside a Docker container (the dev container, under
# Docker Desktop), so "$(hostname)" names that container. On a bare Linux
# host, use --network host instead.
IMAGE=public.ecr.aws/nginx/nginx:1.28.0@sha256:73a15a021433343835d9908f25bf01b8d42a2113a41e9c9e28b6a89b82b54f96
docker create --name sf1320-nginx --network container:"$(hostname)" \
  --cpuset-cpus "$CPUS" "$IMAGE"
sed "s/^worker_processes  auto;/worker_processes  $N;/" stock-nginx.conf > nginx.conf
docker cp nginx.conf sf1320-nginx:/etc/nginx/nginx.conf
docker cp default.conf sf1320-nginx:/etc/nginx/conf.d/default.conf
docker cp tls/. sf1320-nginx:/etc/nginx/tls
docker start sf1320-nginx
docker exec sf1320-nginx cat /sys/fs/cgroup/cpu.stat  # before and after
# The relay, on the runner CPUs: RELAY_CPUS is 4-11 (C4) or 8-11 (C16).
# UPSTREAM is 8443 (A) or 3536 (B).
# The extra matrix adds ",nodelay" to both addresses.
taskset -c "$RELAY_CPUS" socat TCP-LISTEN:9100,fork,reuseaddr,bind=127.0.0.1 \
  OPENSSL:127.0.0.1:$UPSTREAM,verify=0 &
```

`stock-nginx.conf` is the image's `/etc/nginx/nginx.conf`. The runner call
is the one in #1929 part 6 with
`CAPACITY_RUNNER_ENDPOINT=ws://127.0.0.1:9100`.

These outputs were registered on signal-fish-cloud#1320 before the first
run: the baseline table, and the step 3 trigger (nginx at least 25% of
origin CPU in A).

Median of the valid runs (min-max), us per receipt. Origin is server
plus nginx.

| Cell | Topology | Origin | Server | nginx | nginx share | p99 latency (ms) |
| --- | --- | --- | --- | --- | --- | --- |
| C4 | A | 39.9 (39.2-76.6) | 17.0 | 23.3 | 57.5% (53.1-58.4) | 36.7 |
| C4 | B | 24.5 (22.6-25.1) | 24.5 | - | - | 36.9 |
| C16 | A | 22.1 (21.5-25.1) | 12.6 | 9.5 | 43.0% (42.7-43.4) | 113 |
| C16 | B | 15.1 (14.9-15.6) | 15.1 | - | - | 10.0 |

- The step 3 trigger fires in both cells. nginx is 57.5% of origin CPU in
  C4 and 43.0% in C16. Most of nginx's CPU is system time (19.3 of 23.3
  us in C4).
- With the server's own TLS, origin CPU is 38.7% lower in C4 and 31.5%
  lower in C16. Both medians are below A's minimum. TLS adds 44% to
  server CPU in C4 and 20% in C16.
- 19 of 20 runs were valid. The runner marked C16 position 9 (A) invalid
  for host pauses, and C4 in the same position is the 76.6 us outlier.
- The relay set no `TCP_NODELAY`: C4 p99 latency was about 36 ms in both
  topologies, against 3-4 ms without the relay.

Extra evidence, collected after the registered result and not part of the
rule: the same matrix with `nodelay` on both relay sockets (19 of 20 runs
valid; C16 position 7 (B) was invalid).

- nginx is 54.3% of origin CPU in C4 and 42.2% in C16.
- Origin CPU with the server's own TLS is 36.4% lower in C4 and 39.1%
  lower in C16, below A's minimum in both cells.
- C4 p99 latency is 10.0 ms in A and 5.8 ms in B.

Step 3, 2026-12-08: (a) a tuned nginx against (b) server-side TLS,
locally. Arm T is A plus `proxy_buffer_size 64k` on the two WebSocket
routes. After an upgrade, nginx moves data in each direction through a
buffer of that size, whose default is one page (4 KiB). `tcp_nodelay` is
already on by default and applies to upgraded connections. The tunnel
writes with `SSL_write` directly, so `ssl_buffer_size` does not apply.
Session reuse changes only handshakes. Source, nginx 1.28.0:
`ngx_http_upstream_process_upgraded` in `src/http/ngx_http_upstream.c`,
and `ngx_ssl_write` and `ngx_ssl_send_chain` in
`src/event/ngx_event_openssl.c`. nginx refused the
setting alone, so T also sets `proxy_buffers 4 64k` and
`proxy_busy_buffers_size 128k`, only to pass its config check
(registration amendment). The relay had `nodelay`. The order was A T B B
T A A T B B T A A T B, and each position ran C4, then C16. 29 of 30 runs
were valid; C16 position 10 (B) had host pauses.

| Cell | Arm | Origin | Server | nginx | nginx share |
| --- | --- | --- | --- | --- | --- |
| C4 | A | 36.5 (36.3-36.9) | 16.8 | 19.8 (19.6-20.1) | 54.3% |
| C4 | T | 38.0 (35.1-40.2) | 17.0 | 20.8 (18.7-22.4) | 54.9% |
| C4 | B | 22.8 (21.6-23.4) | 22.8 | - | - |
| C16 | A | 22.0 (21.9-22.6) | 12.6 | 9.4 (9.4-9.6) | 42.7% |
| C16 | T | 21.3 (21.0-22.4) | 12.6 | 8.8 (8.6-9.3) | 41.4% |
| C16 | B | 14.8 (14.5-15.7) | 14.8 | - | - |

- Tuning nginx barely helps. nginx CPU rose 4.9% in C4, above A's
  maximum, and fell 6.3% in C16, below A's minimum.
- On CPU, (b) wins. Its origin CPU is 40.0% below T's in C4 and 30.2%
  below in C16, and below T's minimum in both cells.
- Decision, 2026-12-08: the owner chose (b), to be confirmed on AWS. #1975
  adds to the server the two jobs nginx does on the origin today: the
  CloudFront origin-header gate and certificate reload. Production keeps
  nginx until step 2, the run on a t4g.micro, confirms the gain; the cloud
  change then gets its own issue.

Step 2, 2026-12-09: the production-shaped run, on AWS (#1939 window 3).

- Origin: a t4g.micro (Graviton2, 2 vCPUs) in unlimited mode, AMI
  `al2023-ami-2023.12.20261204.0-kernel-6.18-arm64` (Amazon Linux 2023,
  the production origin's family), kernel 6.18.65, clocksource
  `arch_sys_counter`. The generator was a c6g.2xlarge in the same zone
  (us-west-1a).
- Server: `58eacca0`, built with `--profile profiling --features tls`
  (ring provider), run natively with the #1926 profile config.
- nginx: the production image with host networking and the image's own
  `nginx.conf` (`worker_processes auto`, 2 workers here). The site is the
  production server block with the step 1 changes, on port 443.
- The runner connected through a socat TLS relay on the generator, with
  `nodelay` on both sockets. nginx CPU came from its container's cgroup
  `cpu.stat`, and server CPU from `/proc/<pid>/stat`.
- The order was A B B A A B B A A B, and each position ran C4, then C16.
  C16 ran at 250 messages/s per sender, the highest probed rate at which
  both topologies were valid. 19 of 20 runs were valid; C16 position 8
  (A) had a 12 ms host pause on the generator.
- Amendment, posted after the registered matrix and before these runs:
  C16 at 125/s in the same order, and one profile of B. It is extra
  evidence, not the registered result. All 11 runs were valid.

| Cell | Arm | Origin | Server | nginx | nginx share | p99 latency (ms) |
| --- | --- | --- | --- | --- | --- | --- |
| C4 | A | 45.2 (44.0-46.1) | 24.3 | 20.9 | 46.3% (45.8-46.6) | 7.4 |
| C4 | B | 30.5 (29.9-33.2) | 30.5 | - | - | 4.6 |
| C16, 250/s | A | 14.9 (14.0-17.5) | 7.5 | 7.4 | 49.7% (48.6-51.3) | 7.0 |
| C16, 250/s | B | 16.1 (14.8-18.9) | 16.1 | - | - | 274 |
| C16, 125/s | A | 16.0 (13.8-16.8) | 8.0 | 8.1 | 50.3% (48.6-53.4) | 5.7 |
| C16, 125/s | B | 10.8 (10.0-11.2) | 10.8 | - | - | 4.5 |

- The step 3 trigger fires again: nginx is 46.3% of origin CPU in C4 and
  49.7% in C16.
- C4: with the server's own TLS, origin CPU is 32.5% lower, below A's
  minimum.
- C16 at 250/s, the registered result: B is 8.6% higher, inside A's
  range. At this rate the load needs 1.78 vCPUs in A and 1.94 in B, of
  2. B fell behind in every run (p50 latency 70 ms to 1.2 s), and A was
  at its edge (one valid A run had p99 1.4 s). CPU per receipt at
  saturation does not compare, and B's was 50% above its value at 125/s.
  These runs do not show why.
- C16 at 125/s: with the server's own TLS, origin CPU is 32.7% lower,
  below A's minimum. The server's TLS adds 2.8 us per receipt (2.5 us
  locally).
- Profile of B in C16 at 125/s (10,715 samples, none lost): ring's
  AES-GCM (`ring_core_0_17_14__aes_gcm_enc_kernel`, 5.6%) and the other
  ring and rustls leaf frames are 9.0% of server CPU, about 1.0 us per
  receipt. The kernel is 48% (`handle_softirqs` 13.5%), and the
  outline-atomic helpers are 11.7%.
- Steal time was 0-1 tick per run. The host used 9.0 CPU credits, all
  surplus, because an unlimited t4g.micro launches with no balance. The
  surplus balance peaked at 5.3 credits, and nothing was charged while
  the host ran. The ENA counters `bw_out_allowance_exceeded` and
  `pps_allowance_exceeded` stayed at 0. `bw_in_allowance_exceeded` was
  705 since boot and did not grow during the 125/s runs.
- Decision, 2026-12-09: the owner confirmed (b). The gain holds in C4 and
  in C16 below saturation. Reopen condition: if the cloud change's
  capacity check shows the server's own TLS saturating an origin at a
  lower rate than nginx does, as in C16 at 250/s here, the decision
  reopens. #1975 proceeds, and the cloud change is signal-fish-cloud#1329.
- Step 4 (re-measure after write coalescing) is met: every #1320 run used
  a build that contains #1928.

signal-fish-cloud#1329 step 3, 2026-12-12: the capacity check, registered
on signal-fish-cloud#1329 before the run. It ran in the v0.16.0 window,
after the #1931 part 4 matrix.

- Setup as in step 2: a t4g.micro (unlimited) on Amazon Linux 2023, the
  c6g.2xlarge generator with the socat relay, and the production nginx
  server block. The server in both topologies is the v0.16.1 aarch64
  release binary (PGO).
- C16 at 150, 200, 250, 300 and 350 messages/s per sender, in the order
  A B B A A B at each rate: 3 runs per topology and rate.
- The rule, as registered:
  - a run trips when its p99 exceeds 50 ms or the generator-lag check
    fails;
  - a run that the runner marks invalid for another reason does not count;
  - a rate trips when at least 2 counted runs trip, and has no result with
    fewer than 2 counted runs;
  - if B saturates at a lower rate than A, (b) reopens.

p99 latency of each run, in ms (* invalid: missing and outstanding
deliveries, so the run does not count):

| Rate | A | B | Origin CPU, A / B (us per receipt) |
| --- | --- | --- | --- |
| 150 | 5.4, 5.5, 5.4 | 4.2, 4.3, 4.2 | 13.9 / 9.0 |
| 200 | 6.2, 6.0, 53.1 | 4.4, 3.7, 4.2 | 13.0 / 8.6 |
| 250 | 5.8, 5.7, 5.4 | 4.1, 3.8, 175 | 13.2 / 8.6 |
| 300 | 7.9, 2,615\*, 2,148 | 416, 1,776, 918 | - |
| 350 | 1,487, 3,750\*, 2,241\* | 2,523\*, 1,883, 1,846 | - |

- The result, as registered: B trips at 300 (3 of 3). A passes at 300 (1
  trip of 2 counted runs), and 350 has no result for A (1 counted run). So
  A saturates above 300, at a rate that the sweep does not fix, and B at
  300. B saturates at a lower rate, and (b) reopens.
- The excluded runs fell behind: their p99 was 2.2-3.7 s. If they counted,
  both topologies would trip at 300, and (b) would stand. The rule did not
  foresee that a saturated run can also lose deliveries.
- Below saturation, B's origin CPU per receipt is 34-35% lower than A's,
  and its p99 is lower. Each topology had one marginal trip below 300: A
  at 200 (53 ms) and B at 250 (175 ms).
- With the release build, B no longer falls behind at 250 in most runs: in
  step 2 (server `58eacca0`), B fell behind in every C16 run at 250.
- Diagnostic, not registered: one more run per topology at 300, with
  per-CPU counters. Both vCPUs were 92-100% busy in both topologies, with
  21-28% in softirq. The ENA counters `bw_out_allowance_exceeded` and
  `pps_allowance_exceeded` stayed at 0. No surplus credits were charged.
- Decision, 2026-12-12: the owner chose a rerun with an amended rule
  before deciding (b). Every run with p99 above 50 ms trips, also a run
  that the runner marks invalid, and the sweep covers 250-300 messages/s in
  finer steps, with 5 runs per topology and rate. The cloud change waits
  for that result.

signal-fish-cloud#1329 step 3 rerun, 2026-12-12 (window 6, registered in
signal-fish-cloud#1329 before the run):

- Setup: the same t4g.micro, v0.16.1 binary, generator and C16 cell as
  the first check. Rates 250-300 messages/s in steps of 10, low to high,
  with 5 runs per topology and rate in the order A B B A A B B A A B.
- Amended rule: a run trips when its p99 is above 50 ms or the
  generator-lag check fails, also a run that the runner marks invalid. A
  topology trips at a rate when 3 or more of its 5 runs trip. Its
  saturation rate is the lowest rate where it trips. (b) reopens when B
  saturates at a lower rate than A.
- All 60 runs completed. The t4g.micro was charged no surplus credits.

Runs that trip, of 5:

| Rate | A (nginx) | B (server TLS) |
| --- | --- | --- |
| 250 | 1 | 1 |
| 260 | 0 | 0 |
| 270 | 0 | 2 |
| 280 | 1 | 4 |
| 290 | 4 | 5 |
| 300 | 1 | 5 |

Medians of 5 runs, for context:

| Rate | A origin us/receipt | B origin us/receipt | A p99 ms | B p99 ms |
| --- | --- | --- | --- | --- |
| 250 | 13.31 | 8.57 | 5.87 | 4.17 |
| 260 | 13.28 | 8.61 | 6.46 | 4.28 |
| 270 | 13.45 | 10.97 | 6.63 | 34.14 |
| 280 | 13.51 | 12.01 | 7.13 | 67.33 |
| 290 | 16.31 | 13.60 | 1694.72 | 223.74 |
| 300 | 13.17 | 14.33 | 7.49 | 738.30 |

- The result, as registered: A saturates at 290 and B at 280, so (b)
  reopens. A does not trip steadily: at 300 only 1 of its 5 runs trips.
- Up to 260 messages/s, B uses about 35% less origin CPU per receipt than
  A, with a lower p99. From 270, B's p99 rises first, although B still
  uses less CPU per receipt.
- Decision, 2026-12-13: the owner chose to profile first: per-CPU
  statistics and `perf` on B at 260-290 messages/s, to find why its p99
  rises before A's. (b) is decided on that evidence.

signal-fish-cloud#1329 probe, 2026-12-13 (window 7, registered in
signal-fish-cloud#1329 before the run, with four hypotheses and no decision
rule):

- Setup: the same t4g.micro and C16 cell, both topologies at 260-290
  messages/s, 20 runs. The runs used the v0.16.1 release binary, with
  per-thread CPU and run-queue wait, softirq, softnet and retransmit
  counters, and the server's metrics every 250 ms. The `perf` runs used a
  symbolized build of the same tag with a locally trained PGO profile,
  because the release profile covers no function of a local build.
- H1, CPU contention between threads: rejected. B's workers waited 5-10 ms
  per second in the run queue.
- H2, softirq work deferred to `ksoftirqd`: rejected. `ksoftirqd` used at
  most 0.2% CPU, and no packet was dropped or squeezed.
- H3, TCP retransmits on the origin: rejected. The origin retransmitted 0-1
  segments per run.
- H4, a change of mode in the server: found. Frames per flush separates
  the results of 72 of the 80 runs of windows 6 and 7. B runs with 1.56
  frames per flush or fewer all tripped (14 of 14), and B runs with 2.98 or
  more all passed (18 of 18). The 8 B runs between, at 1.73-2.69, were
  mixed: 5 tripped. A runs with 1.63-2.58 tripped (9 of 9), and A runs with
  2.70 or more passed (31 of 31).
- In the low mode, a delivery costs 0.72-0.75 socket writes (0.28-0.31 in
  the good mode), about twice the TCP segments per receipt, and 13-15 us of
  origin CPU per receipt (8-9 us). A run that enters the low mode stays
  there.
- `perf`, B at 280 in the good mode: kernel 44% of server CPU, server code
  38% (AES-GCM 6.7%, outline atomics about 10%), libc 5.6%.
- Decision, 2026-12-13: the owner chose to fix the coalescing first
  (#2009), release the fix, then rerun the (b) check. Regional origins keep
  nginx until then.

signal-fish-cloud#1329 (b) rerun on v0.16.2, 2026-12-13 (window 10,
registered in signal-fish-cloud#1329 before the run):

- Setup: the amended rerun's setup, sweep and rule, with the v0.16.2
  release binary, which contains #2009. After the sweep, context runs at
  320-400 messages/s (3 runs per topology and rate) are reported outside
  the rule.
- All 90 runs completed. No run tripped: both topologies saturate above
  300 messages/s, so (b) stands. In the context runs, neither topology
  tripped up to 400.
- Origin CPU per receipt, median of the 30 sweep runs: A 11.30 us, B 6.56
  us (42% less). On v0.16.1 at 250-260 messages/s, the medians were about
  13.3 us and 8.6 us.
- Latency, median of the sweep runs: p99 A 5.45 ms, B 3.60 ms; the highest
  p99 of any sweep run is 8.54 ms (A) and 4.00 ms (B).
- Decision: (b) stands. Regional origins move to the server's own TLS in
  signal-fish-cloud#1329 step 4, a follow-up outside this campaign.

Not measured here: CloudFront's TLS and TCP behavior on the origin leg.
The runs, the configs and the scripts are kept locally under
`progress/20261208-1320-nginx/`, which is gitignored.

### #2009 coalesced writes under load

Method, registered in #2009 before any run: A is the PR base, B the PR
head, both built with the release command without PGO. Step 1 is a local
aarch64 ABBA (C2, C4, C16; server on 2 CPUs). Step 2 is an AWS ABBA on the
c6g.large and the c6i.large with the #1931 part 2 method. Step 3 is a
t4g.micro capacity sweep with the server's own TLS, C16 at 260-400
messages/s in steps of 20, 3 runs per arm and rate. In step 3, a run trips
when its p99 is above 50 ms or the generator falls behind, and an arm
trips at a rate when 2 of its 3 runs trip.

Accept rule: on the c6g.large, B is at least 3% below A's median and below
A's minimum in C4 or C16, with every run valid. In no cell on either host
is B's median CPU above A's maximum, or B's median p99 above A's maximum
p99. B saturates at a higher rate than A on the t4g.micro.

First change, 2026-12-13 (PR #2010 head `54c2b500`, window 8): with timer
batching off, the live writer yields once to the runtime before every
drain, so a fan-out that became runnable with it queues its frames for the
same flush.

- Step 1, local: C2 -4.9%, C4 -9.5%, C16 -49.0%. In C16, 4 of 5 A runs
  collapsed (1.39 frames per flush); no B run did (4.97).
- Step 2, server CPU per receipt, B against A:

| Host | C2 | C4 | C16 |
| --- | --- | --- | --- |
| c6g.large | +5.2% | -15.6% | A 0 of 5 runs valid |
| c6i.large | +1.1% | -12.9% | -43.0% |

- On the c6g.large in C16, all 5 A runs collapsed (1.26-1.40 frames per
  flush, p99 2.0-2.3 s). All 5 B runs stayed coalesced (3.61-4.14), with a
  p99 of 51-83 ms.
- Step 3: A saturates at 280 messages/s. B does not saturate in the sweep:
  at 400, 1 of its 3 runs trips. From 300 up, 9 A runs lost deliveries; no
  B run did.
- Result: rejected as registered. In C2, a recipient has one sender, so the
  yield cannot gain a frame, and on the c6g.large it costs 2.5 us of user
  time per receipt: B's median is above A's maximum. B's median p99 is also
  0.07-0.26 ms above A's maximum in C2 on both hosts and in C4 on the
  c6i.large.
- Decision, 2026-12-13: the owner chose an adaptive variant, measured with
  the same steps and rule.

Variant, 2026-12-13 (PR #2010 head `24598e93`, window 9): each connection
keeps a credit. A live write with more than one frame sets it to 16, and
each write with one frame spends one unit. The writer yields before its
drain only while the credit is above 0, so a connection whose writes carry
one frame never yields.

- Step 1, local: C2 +1.5% (inside A's range, 1.00 frames per flush in both
  arms), C4 -9.3% (1.21 to 1.74 frames per flush), C16 -45.3% (1.32 to
  4.90).
- Step 2, server CPU per receipt, B against A:

| Host | C2 | C4 | C16 |
| --- | --- | --- | --- |
| c6g.large | -2.5% | -15.0% | A 0 of 5 runs valid |
| c6i.large | +1.6% | -12.8% | -43.8% |

- In C2, both arms carry 1.00 frames per flush on both hosts, so the
  variant never yields there. In C4 and C16, B's frames per flush match the
  first change's (c6g.large C16 3.71-3.87, c6i.large C16 5.78-5.92).
- Step 3: A saturates at 280 messages/s. B does not saturate in the sweep:
  at 400, 1 of its 3 runs trips.
- Result: rejected as registered, in one cell. On the c6i.large in C2, B's
  median p99 (2.80 ms) is 0.01 ms above A's maximum (2.79 ms). Every other
  check holds, also with invalid runs counted.
- B's C16 p99 on the c6g.large is 70-241 ms, against 51-83 ms for the first
  change in window 8, at the same frames per flush.
- Decision, 2026-12-13: the owner accepted the variant, overriding the rule
  for that cell, where the variant does not run. Merged as PR #2010
  (`8f81dc12`).

### #1941 Notify wakeups

Part 1 (PR #1971, `00482a11`) cuts three kinds of wakeup that find no
work. It does not change delivery, close, or backpressure behavior.

- The reliable-sojourn watcher wakes only when the first resident
  reliable frame is queued. A later frame is stamped no earlier, so it
  cannot move the oldest reliable age. Nine reliable enqueues into an
  empty queue went from 9 notifications to 1.
- The receive tries the queue before it registers a waiter, and tries
  again after it registers one. With items ready, 4 receives went from 4
  waiter registrations to 0.
- Inbound and outbound activity update the ping-probe state silently
  while no probe is active. A `watch` send calls `notify_waiters` on 8
  `Notify` slots, and each call takes a mutex even with no waiter
  (tokio 1.54.1).
- Not changed: `ConnectionCloseListener::closed()` still makes a new
  `watch` waiter on each receive-loop round.

Part 2, 2026-12-08: end-to-end measurement. Arm A is `6874989a`, `main`
before #1971. Arm B is `00482a11`, the #1971 merge. Nothing else lies
between them. The builds, the server launch, the runner, the CPU measure
and the order are the ones in #1929 part 6 (A from a worktree into its own
target directory; one runner binary from B for both arms). Server SHA-256
`1e8aad1e...` (A) and `487bb2a4...` (B).

These targets were registered on #1941 before the first build. #1941's
Green asks that "ABBA runs on C16 and C4 meet the #1921 rules":

- C16 and C4: B's median CPU per receipt at least 3% below A's median and
  below A's minimum;
- C16 and C4: every run valid (exact delivery);
- C2 and the secondary measures: reported, no target.

Median of 5 runs (min-max), as in #1929 part 6.

| Cell | Arm | CPU | User | System | Context switches | Socket writes | p99 latency (ms) |
| --- | --- | --- | --- | --- | --- | --- | --- |
| C2 | A | 39.5 (30.7-40.2) | 13.2 | 26.2 (19.4-28.0) | 0.071 | 1.001 | 4.28 (4.18-4.56) |
| C2 | B | 39.3 (39.3-39.8) | 12.2 | 27.0 (26.5-28.3) | 0.074 | 1.001 | 4.34 (4.18-4.39) |
| C4 | A | 19.8 (17.3-21.4) | 7.0 | 12.7 (10.7-14.3) | 0.029 | 0.834 | 4.28 (3.95-4.86) |
| C4 | B | 18.9 (18.7-20.0) | 6.4 | 12.7 (12.4-13.0) | 0.029 | 0.832 | 4.30 (4.03-4.32) |
| C16 | A | 13.3 (13.2-13.5) | 4.7 | 8.5 (8.3-8.8) | 0.070 | 0.562 | 3.06 (2.92-3.27) |
| C16 | B | 12.7 (12.6-12.7) | 4.1 | 8.6 (8.0-8.6) | 0.071 | 0.556 | 2.88 (2.65-3.43) |

- C16 passes. CPU fell 4.6%, and B's median is below A's minimum. User
  time fell 12.7%, below A's minimum; system time is inside A's range.
  All 10 runs were valid.
- C4 misses. CPU fell 4.2%, but B's median is inside A's range (A's
  minimum is 17.3 us). User time fell 9.2%, below A's minimum; system
  time is unchanged. All 10 runs were valid.
- C2 (reported only): CPU fell 0.7%, inside the noise.
- Context switches and socket writes per receipt move by at most 3.2% in
  any cell.
- Position 1 (arm A) ran while the host was quieter: C2 CPU was 30.7 us
  there and 38.8-40.2 us in every later run. A's C4 minimum comes from
  that run. It stays in the result, because the rule takes A's range as
  it is.
- As registered, #1941's Green fails on C4. The decision goes to the
  owner.
- Decision, 2026-12-08: the owner accepted #1941 on C16, the cell where
  `Notify` was the largest share (5.5%). The C4 miss stands as measured:
  C4 shows no CPU change beyond the noise. #1971 stays.
- Reopen condition: #1939 runs the same A/B in C4 and C16 on c6g.large
  (`00482a11` against `6874989a`, 5 runs per arm, ABBA). If B's median
  CPU per receipt in C4 is above A's range there, reopen #1941.

Extra evidence, collected after the registered result and not part of the
rule:

- A C4 and C16 replication in the same order (5 runs per arm per cell,
  all valid): C16 CPU fell 4.2%, and B's median (12.58) is below A's
  minimum (12.93). C4 CPU fell 1.4%, inside the noise.
- Both matrices together (10 runs per arm): C16 CPU fell 3.8%, below A's
  minimum, and user time fell 12.9%. C4 CPU rose 1.2%, inside A's range
  (17.3-21.8 us); user time fell 8.4%, and system time is inside the
  noise. In C4, system time is about two thirds of server CPU, and it
  moves more between runs than the user-time gain.
- Not measured here: saturation, the AWS hosts (#1939), and nginx
  (signal-fish-cloud#1320).
- The runs, the build logs, the scripts and the analysis are kept locally
  under `progress/20261208-1941-part2/`, which is gitignored.

Reopened, 2026-12-09: the #1939 step 9 rule fired on c6g.large. C4 was
+2.4%, and C16 fell 6.5%. See "#1939 AWS confirmation of #1926".

Closed again, 2026-12-09: the window 2 replication on a new c6g.large gave
C4 -1.8%, inside A's range. Both windows pooled (10 runs per arm) give
+0.4%. That pool mixes two hosts whose CPU per receipt differs by about
10%, so it is context only; the A/B result is the one inside each window.
The owner accepted #1941 on C16 again, and #1971 stays.

### #1939 AWS confirmation of #1926

Window 1, 2026-12-08: the base cells on c6g.large and c6i.large, and
the reopen checks for #1928, #1929 and #1941 on c6g.large.

- Hosts: us-west-1a, one cluster placement group, Ubuntu 24.04, kernel
  7.0.0-1021-aws. The generator was a c6g.2xlarge. The servers were a
  c6g.large (Neoverse-N1, clocksource `arch_sys_counter`) and a c6i.large
  (Xeon Platinum 8375C, clocksource `tsc`). Unattended upgrades and snapd
  were stopped on all three hosts.
- Method: the #1928 method, with these changes, because a server host has
  2 vCPUs:
  - The runner ran on the generator and connected over the private
    network, not loopback.
  - The server was not pinned. It had both vCPUs of its host in every
    cell.
  - The generator started a fresh server for each run over SSH and read
    the server's `/proc/<pid>/stat` before and after the runner.
- Amendment, before any matrix run: C16 ran at 250 messages/s per sender.
  At 500/s a 2-vCPU host cannot carry C16: in a smoke run the server
  delivered 681k of about 2.4M receipts, and p99 was 1.94 s.
- All 80 runs were valid: 30 base runs, 10 for step 7, and 20 each for
  steps 8 and 9, which ran two cells each. Steal time was 0-1 tick per
  run.

```bash
# Builds: aarch64 natively; amd64 with a cross compiler (glibc 2.36).
cargo build --locked --profile profiling --features tls --bin signal-fish-server
CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS= \
  CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
  cargo build --locked --target x86_64-unknown-linux-gnu \
  --profile profiling --features tls --bin signal-fish-server
# One run, on the generator. SERVER is the server host's private IP.
PID=$(ssh "$SERVER" "SIGNAL_FISH_CONFIG_PATH=profile-config.json \
  nohup ./signal-fish-server > server.log 2>&1 < /dev/null & echo \$!")
until curl -sf "http://$SERVER:3536/v2/health" > /dev/null; do sleep 0.2; done
ssh "$SERVER" "awk '{print \$14, \$15}' /proc/$PID/stat"  # before and after
CAPACITY_RUNNER_ENDPOINT=ws://$SERVER:3536 ./capacity_runner \
  --include-ignored --exact \
  a_standalone_env_configured_run_writes_artifacts_and_replays
ssh "$SERVER" "kill -TERM $PID; while kill -0 $PID 2> /dev/null; do sleep 0.1; done"
```

The cell variables are the ones in the #1928 commands, except
`CAPACITY_RUNNER_RATE_PER_SENDER=250` for C16.

Base cells at `58eacca0`, 5 runs per cell. Medians, with the range for
CPU; CPU is server CPU per receipt in us.

| Host | Cell | CPU | System share | Writes per receipt | p99 (ms) |
| --- | --- | --- | --- | --- | --- |
| c6g.large | C2 | 39.8 (38.0-41.7) | 30% | 1.00 | 3.26 |
| c6g.large | C4 | 22.7 (22.4-23.6) | 34% | 0.73 | 3.42 |
| c6g.large | C16 | 7.5 (7.0-7.6) | 39% | 0.28 | 3.59 |
| c6i.large | C2 | 25.0 (24.8-25.7) | 37% | 1.00 | 2.61 |
| c6i.large | C4 | 15.5 (15.3-16.0) | 40% | 0.76 | 3.11 |
| c6i.large | C16 | 5.0 (4.7-5.2) | 45% | 0.32 | 2.73 |

- System time is 30-45% of server CPU on AWS, against 58-65% locally.
  Two local effects add to the local share. On the local WSL2 host, the
  clocksource has no vDSO path, so each `clock_gettime` is a syscall
  (#1926 measured this). The AWS clocksources support the vDSO; step 5
  checks that the reads stay out of the kernel. Over loopback, the
  kernel charges the receive path of the client side to the sending
  server. So this table does not compare directly with the local tables.
- c6i.large uses 32-37% less server CPU per receipt than c6g.large.

Reopen checks on c6g.large, ABBA (A B B A A B B A A B), 5 runs per arm.

| Step | Measure | A | B | B vs A | Result |
| --- | --- | --- | --- | --- | --- |
| 7, #1928 | C4 p99 (ms) | 4.27 (4.00-4.57) | 3.99 | -6.7% | stays closed |
| 7 | C4 CPU | 30.0 (29.0-31.4) | 27.3 | -8.9% | below A's min |
| 8, #1929 | C2 CPU | 41.7 (40.4-43.6) | 42.3 | +1.3% | stays closed |
| 8 | C4 CPU | 26.9 (26.1-28.0) | 23.4 | -13.1% | below A's min |
| 9, #1941 | C4 CPU | 23.18 (22.72-23.64) | 23.73 | +2.4% | reopens |
| 9 | C16 CPU | 7.7 (7.3-8.1) | 7.2 | -6.5% | below A's min |

- Arms: step 7 `d2c3178b` (A) and `a5cbb557` (B); step 8 `53d8bea1` and
  `13e00f6b`; step 9 `6874989a` and `00482a11`.
- #1928 stays closed: B's C4 p99 median is below A's range. On Graviton,
  coalescing also cuts C4 CPU by 8.9%. Locally the C4 change was inside
  the noise.
- #1929 stays closed: B's C2 CPU median is inside A's range.
- #1941 reopens: B's C4 CPU median is 0.09 us above A's maximum. The C16
  gain holds on Graviton.
- Decision, 2026-12-09: the owner chose to replicate and profile before
  deciding. Window 2 runs a second C4 ABBA for #1941 on c6g.large and
  profiles each arm. Then the owner chooses to keep #1971, fix the C4
  cost, or revert it.
- Cost: three hosts for 42 minutes, about $0.37. All tagged resources
  were deleted.
- The runs, the scripts and the analysis are kept locally under
  `progress/20261208-1939-aws/`, which is gitignored.

Window 2, 2026-12-09: the #1941 replication, the step 4 profiles, step 5,
and step 6. The hosts and the method were the same as in window 1. All 33
matrix runs and the 3 resumed saturation runs were valid.

- Profiles: one user-space profile (the "CPU Profiling" recipe) and one
  kernel profile for each cell on each host, at `58eacca0`.
  `perf_event_paranoid` was -1 on these throwaway hosts.
- Amendment, before any matrix run: the call graphs. On c6g.large, perf
  7.0.14 unwinds DWARF with libdw only. There, 88-90% of the samples had
  no frames at all, so the recipe used `--call-graph fp`; Rust keeps frame
  pointers on aarch64. On c6i.large the recipe used
  `--call-graph dwarf,65528`, because the default 8 KiB stack copy gave
  stacks 4.5 frames deep. The named-leaf share was 0.97-0.99 in every
  profile.

```bash
# c6g.large; on c6i.large use --call-graph dwarf,65528 --user-callchains.
perf record -F 999 --all-user --call-graph fp -p "$PID" -o perf.data
perf script --no-inline -i perf.data > server.noinline.txt
python3 scripts/perf_cpu_buckets.py server.noinline.txt \
  --utime "$UT" --stime "$ST"
# Kernel profile.
perf record -F 999 --all-kernel -g -p "$PID" -o perf.data
perf report -i perf.data --stdio --no-children --sort sym -g none
# Step 5: the #1926 clock counter.
LD_PRELOAD="$PWD/libclockcount.so" CLOCKCOUNT_REPORT="$PWD/clockcount.txt" \
  ./signal-fish-server
```

Shares of server CPU, one profile per cell:

| Bucket | c6g C2 | c6g C4 | c6g C16 | c6i C2 | c6i C4 | c6i C16 |
| --- | --- | --- | --- | --- | --- | --- |
| kernel (stime) | 33.6% | 40.4% | 46.9% | 45.6% | 42.8% | 49.1% |
| locks and atomics | 14.8% | 12.8% | 14.6% | 4.6% | 4.7% | 4.7% |
| tungstenite | 5.7% | 5.0% | 4.8% | 6.1% | 7.5% | 6.0% |
| tokio scheduler | 5.5% | 5.1% | 3.8% | 5.0% | 5.1% | 4.1% |
| serde_json decode | 3.6% | 4.9% | 1.3% | 3.7% | 6.4% | 2.8% |
| tokio timer | 3.4% | 3.5% | 3.5% | 2.5% | 2.3% | 2.5% |
| allocation and memcpy | 1.6% | 1.4% | 0.6% | 3.8% | 5.1% | 4.4% |
| clock reads outside tokio | 1.1% | 1.2% | 1.5% | 1.9% | 1.0% | 1.7% |
| other | 29.0% | 24.6% | 22.4% | 24.6% | 23.5% | 23.5% |

- On c6g.large, locks and atomics take 13-15% of server CPU, about 3
  times the c6i.large share. The frames are the `__aarch64_*`
  outline-atomic helpers. A `target-cpu=neoverse-n1` build (#1931 arm B)
  inlines LSE atomics instead.
- The kernel profiles show TCP transmit, softirq handling and the ENA
  driver on top. On c6g.large, no kernel symbol is above 4.5% of kernel
  samples. On c6i.large, `handle_softirqs` is 12%.
- Step 5: the server reads the clock 13.2 (C2), 6.4 (C4) and 4.0 (C16)
  times per receipt on c6g.large, and 13.6, 6.7 and 2.5 times on
  c6i.large. The #1926 probe measured 32 ns per `clock_gettime` on
  c6g.large and 20 ns on c6i.large, with no system time, so the reads
  stay out of the kernel. Clock reads cost about 1-2% of server CPU here,
  against 18-30% on the local host (#1926 H3).
- Step 6: C4 on c6g.large passes at 180 messages/s per sender, 6 times
  the cell's rate (54k receipts/s, p99 5.4 ms). At 240/s, p99 was 225 ms.
  A harness bug stopped the ladder after a valid run at 60/s; it resumed
  at 120/s after the fix.
- #1941 replication: see "#1941 Notify wakeups". The same build used
  about 10% more CPU per receipt on the window 2 c6g.large than on the
  window 1 host, so A/B comparisons must stay inside one window.
- Rules, as written: #1930 reopens (decode 6.4% in c6i.large C4), and
  #1927 stays closed (timer 3.4-3.5% on Graviton).
- The #1921 order: the shares put #1931 first, because a tuned build
  targets the atomics share on Graviton. #1930 follows on amd64.
- Cost: three hosts for 32 minutes, about $0.28. All tagged resources
  were deleted.

Window 3, 2026-12-09: step 2, a t4g.micro behind the production nginx.
It is also signal-fish-cloud#1320 step 2; see "signal-fish-cloud#1320
nginx CPU on the origin" for the host, the method and the results. Steal
time was 0-1 tick per run, and the host used 9.0 CPU credits, all
surplus. Cost: two hosts for 36 minutes, about $0.20. All tagged
resources were deleted. With window 3, every #1939 step is done.

## Limits

- Local results come from one shared WSL2 aarch64 host. Its clock reads are
  syscalls, and its `perf` samples are user space only. Graviton results
  decide clock and timer changes.
- Raw logs stay under the ignored `progress/` path. This record keeps the
  commands, host facts, and summary numbers.
