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

Pending.

### #1924 inbound parse bench and allocation gate

Pending.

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
