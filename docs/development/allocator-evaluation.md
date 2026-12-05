# Allocator evaluation

Issue [#1909](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1909)
asked whether Signal Fish Server should replace the system allocator. This
record answers that question for the current relay workload. The answer is no.

## Decision

Keep the system allocator. Do not add `tikv-jemallocator`, `mimalloc`, or any
other process-wide allocator.

`jemalloc` and `mimalloc` were much faster on a pure cross-thread allocate/free
control. They did not improve the production relay path. On the same host and
source, the system allocator used the same or less CPU per delivered frame,
and both alternatives increased resident memory by about 27-50%. A dependency
and a platform-specific build path are not justified without a measured gain.

## Why this workload is different

The relay path is already allocation-light. The checked-in allocation gates
enforce at most one allocation operation per relay in the healthy fan-out and
production-ingress cells, and zero allocation operations on the steady-state
timing path. See `benches/relay_allocations.rs`.

The server also spends most of its time on socket I/O, JSON parsing, and frame
projection. An allocator reduces wall-clock time only when allocator waits are
a material part of the critical path. The control below proves the host can
show that effect. The relay measurements show it does not occur here.

## Method

Environment:

- Host: Linux aarch64 (WSL2), 12 vCPU, 31 GiB memory, Debian 12.
- Source: `main` at `79d14c74`.
- Profile: release.
- Allocators: system (glibc 2.36), jemalloc 5.3.0, mimalloc 2.0.9, loaded
  with `LD_PRELOAD` so the binary is byte-identical across arms.
- Affinity: `taskset -c 0-7` for the measured process. Exclusive runs, one at
  a time.

The tracked benchmark is `benches/relay_allocator_runtime.rs`. It prints the
mapped allocator, wall throughput, and process CPU time. It has two modes:

- `relay`: four producer tasks and sixteen players on a multi-thread Tokio
  runtime. Each producer parses a 256-byte JSON payload, calls the production
  `broadcast_game_data_with` handoff, and each recipient drains its production
  outbound queue and applies the production game-data projection. The last
  recipient drops the shared message on another worker thread.
- `handoff`: positive control. Producers allocate a 256-byte `Vec<u8>` on one
  worker and send it to consumers on other workers, which drop it. There is no
  production routing or serialization.

Build and run:

```bash
cargo build --locked --release --bench relay_allocator_runtime \
  --features allocation-tracking
BIN=$(ls -t target/release/deps/relay_allocator_runtime-* | grep -v '\.d$' | head -1)

LD_PRELOAD= taskset -c 0-7 "$BIN" --mode relay --samples 5 --sample-ms 2000
LD_PRELOAD=/lib/aarch64-linux-gnu/libjemalloc.so.2 \
  taskset -c 0-7 "$BIN" --mode relay --samples 5 --sample-ms 2000
LD_PRELOAD=/lib/aarch64-linux-gnu/libmimalloc.so.2 \
  taskset -c 0-7 "$BIN" --mode relay --samples 5 --sample-ms 2000
```

Use `--mode handoff --sample-ms 1500` for the positive control. The CSV header
records the allocator that `/proc/self/maps` actually mapped, so a run cannot
be mislabeled.

The end-to-end control used the real server binary and the C2 capacity runner
in external-endpoint mode. The server ran with
`SIGNAL_FISH_CONFIG_PATH` and the same `LD_PRELOAD`; the runner connected over
real WebSockets. Each arm used two rooms, sixteen players per room, 500
scheduled sends per sender per second, a 1 s warm-up, and a 4 s measured
window: 80,000 sends and 1,200,000 exact receipts. The server ran on CPUs 0-7
and the runner on CPUs 8-11. Server CPU is `utime + stime` from
`/proc/<pid>/stat` over the run, divided by receipts.

## Results

### Positive control: cross-thread handoff

Five samples per arm. CPU is process CPU per delivered payload.

| Allocator | Wall messages/s (median) | Range | CPU us per delivery (median) |
| --- | ---: | ---: | ---: |
| system | 1,953,484 | 1,939,218-2,012,029 | 2.4 |
| jemalloc | 5,500,300 | 5,354,841-6,300,848 | 1.1 |
| mimalloc | 4,620,610 | 4,581,409-5,021,884 | 1.3 |

The control shows the expected contention effect: `jemalloc` delivered about
2.8 times the wall throughput and about 2.2 times less CPU per payload.

### Production relay projection

Five samples per arm, 16 players, four producers, 256-byte payload.

| Allocator | Sends/s (median) | Range | CPU us per delivery (median) |
| --- | ---: | ---: | ---: |
| system | 131,613 | 129,102-132,905 | 3.1 |
| jemalloc | 123,485 | 112,643-136,971 | 3.2 |
| mimalloc | 91,398 | 82,143-120,785 | 3.4 |

The system allocator matched or beat the alternatives. No arm produced a
clear wall or CPU gain. `jemalloc` and `mimalloc` were slower per delivery in
this run.

### End-to-end server

Three measured rounds per arm after two system warm-up rounds.

| Allocator | Server CPU s per million receipts (median) | p50 latency us (median) | p99 latency us (median) | RSS KiB (median) |
| --- | ---: | ---: | ---: | ---: |
| system | 16.29 | 1,734 | 3,505 | 16,588 |
| jemalloc | 16.20 | 1,640 | 3,727 | 24,524 |
| mimalloc | 15.97 | 1,934 | 4,267 | 20,852 |

The CPU spread is about two percent and is smaller than the system arm's own
run-to-run range (`16.13-16.47` s per million). Latency changes are mixed and
within host noise. `jemalloc` used about 48% more resident memory and
`mimalloc` about 26% more.

Raw CSV and runner logs are kept under the ignored
`progress/20261205-1909-allocator/` path for this session.

## Limits

- The host is shared. Wall and tail measurements vary by run. The CPU-per-
  delivery columns and the paired positive control are the stable signals.
- One host architecture, one libc, one allocator version. The result is not a
  claim about Windows, macOS, or musl.
- Short capacity windows, not a long-cell qualification. The valid load is
  below the server's saturation point; a higher rate made the runner invalid
  in this environment.
- The relay benchmark exercises the JSON relay path. Binary, TLS, and
  connection-churn workloads are not separately measured here.

## Re-evaluation triggers

Re-measure before adopting an allocator if any of these change:

- A relay or serialization cell starts allocating more than its checked-in
  ceiling, or a new hot path allocates per message.
- A production profile shows `malloc`, `free`, or `drop` frames as a material
  part of CPU time.
- A supported platform reports a startup, latency, or memory defect that the
  system allocator causes.
- A workload becomes CPU-bound on allocation rather than socket I/O.

Use the same paired control. A faster handoff alone is not evidence that the
server relay path benefits.
