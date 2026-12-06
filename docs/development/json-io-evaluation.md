# JSON and I/O CPU evaluation

Issue [#1921](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1921)
asks how to lower the server CPU cost of each delivered message on ARM64
Graviton (production) and amd64. This record keeps the method, results, and
decision of each slice. Line references are at `fa6fdd61`.

## Decision

Pending. Each slice records its own decision below. The campaign decision is
written when #1921 closes.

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

Pending.

### #1926 baseline CPU attribution

Pending.

### #1927 timer and wakeup churn

Pending.

### #1928 coalesced flushes

Pending.

### #1929 raw JSON relay

Pending.

### #1930 SIMD JSON bake-off

Pending.

### #1931 tuned builds

Pending.

### signal-fish-cloud#1320 nginx CPU on the origin

Pending.

## Limits

- Local results come from one shared WSL2 aarch64 host. Its clock reads are
  syscalls, and its `perf` samples are user space only. Graviton results
  decide clock and timer changes.
- Raw logs stay under the ignored `progress/` path. This record keeps the
  commands, host facts, and summary numbers.
