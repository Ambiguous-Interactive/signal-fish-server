# Games per server

Issue [#2014](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/2014)
asks how many concurrent games one server process can hold, and how to
raise that number. This record keeps the method, results, and decision of
each slice. Line references are at `0b5beae7`.

## Result

The campaign ended on 2026-12-24. #2022 (io_uring) stays parked. These are
the room counts of v0.17.0, with fixed interrupt moderation (#2040) on the
t4g.micro. G2 to G32 replay captured browser play with `zstd_stream`. The
other cells send 256 B messages in compact frames. The sustained count
includes the t4g.micro's network limit of 64 Mbit/s each way.

| Cell | t4g.micro | Sustained on the t4g.micro | c7g.xlarge |
| --- | --- | --- | --- |
| G2 | 1,287 | 1,287 | 3,872 |
| G4 | 394 | 330 | 1,102 |
| G8 | 132 and 151 | 104 and 105 | 435 and 478 |
| G16 | 68 | 35 | 189 |
| G32 | 24 | 10 | 72 |
| G64 | 10 | 0 | 26 |
| G128 | 2 | 0 | 5 |
| GI | 568 | 536 | 1,730 |
| GIS | 2,594 | 532 | 10,564 |
| GP2 | 14,230 | 14,230 | not run |

- **Against the start.** Four cells sent the same game data at the start
  (v0.16.2, or v0.16.3 for GP2). On the t4g.micro, with its host setting, G64
  rose from 5 to 10, G128 from 1 to 2, GI from 313 to 568, and GP2 from 3,410
  to 14,230. On the c7g.xlarge, G64 rose from 13 to 26, G128 from 3 to 5, and
  GI from 782 to 1,730. The other cells sent other traffic at the start, so
  their counts do not compare.
- **What gave the most rooms.** Relay without server-wide locks (#2017), less
  memory per connection (#2019), compact frames and `zstd_stream` (#2049,
  #2051), and fixed interrupt moderation on the host (#2040).
- **More with a setting.** `server.core_runtimes` (#2021) gave 20% to 26%
  more t4g.micro G8 rooms and 46% to 54% more on the c7g.xlarge, and up to 9%
  fewer t4g.micro G2 rooms. Per-tick batching in the SDK (#2050) gave 17%
  more sustained G8 rooms and twice the sustained G32 rooms. Both are off by
  default.
- **Tested and not used.** Inline LSE atomics (#2043), aws-lc-rs (#2041),
  kernel TLS (#2023), fan-out changes (#2020) and the global queue first
  (#2124).

## Measure

Games per server is the largest room count of one cell that a server
build holds on one host.

- A run passes when the capacity runner marks it valid (exact delivery, no
  refused join, generator lag within its bound) and its p99
  scheduled-send-to-receipt latency is 50 ms or less.
- At each room count, each arm gets 3 runs in the order A B B A A B. An
  arm holds a room count when 2 or more of its 3 runs pass, and trips when
  2 or more trip.
- The saturation point is the lowest swept room count where the arm trips.
  Games per server is the highest swept room count below it that the arm
  holds.

The parent issue holds the accept rules for code changes and for
feature-gated experiments. Two rules changed during the campaign:

- Since 2026-12-19, a difference in one cell counts only when a second
  window, on new hosts, repeats it.
- Since 2026-12-21, a feature-gated experiment uses the code-change rule
  with sweep steps of at most 5% and a second window, instead of a gain of
  15% or more. A protocol change still needs 15%.

## Cells

All cells use v3 JSON, the Reliable class, and 256 B payloads. Senders in a
room share a tick, with a seed-derived phase per room. AWS runs use the
server's own TLS.

| Cell | Players | Rate per player | Deliveries per room per second |
| --- | --- | --- | --- |
| G2 | 2 | 60 Hz | 120 |
| G4 | 4 | 30 Hz, float-heavy | 360 |
| G8 | 8 | 20 Hz | 1,120 |
| G16 | 16 | 20 Hz | 4,800 |
| G32 | 32 | 20 Hz | 19,840 |
| G64 | 64 | 10 Hz | 40,320 |
| G128 | 128 | 10 Hz | 162,560 |
| GI (idle or lobby) | 8 | 1 Hz | 56 |
| GIS (GI, spread phases) | 8 | 1 Hz | 56 |

GI starts every room's tick in the first tenth of each second. GIS spreads
the ticks over the whole second (`SEND_ALIGNMENT=tick-spread`). In both, a
run also trips when server RSS plus kernel socket memory exceeds 75% of
host memory, or when the server refuses a connection.

## Runner settings

Slice #2015 extends the capacity runner for this campaign. One cell is these
`CAPACITY_RUNNER_*` variables (see `RunConfig::from_env` in
`tests/capacity_runner/config.rs`):

- `ROOMS`, `PLAYERS`, `RATE_PER_SENDER`, `PAYLOAD_BYTES=256`,
  `PAYLOAD_SHAPE` (`float-heavy` for G4, else `padding`),
  `SEND_ALIGNMENT=tick-aligned`, `ENCODING=v3-json`, `CLASS=reliable`.
- `SEND_ALIGNMENT=tick-spread` (#2016) keeps the senders of a room on one
  tick, as `tick-aligned` does, but draws each room's phase below the whole
  period instead of below a tenth of it. At 1 Hz, the GI rooms' ticks then
  cover each second instead of its first 100 ms, as lobbies that start at
  independent times do. The registered GI cell keeps `tick-aligned`.
- `ROOMS` goes up to 34,696. Rooms from 1,000 use room codes that start
  with a letter. Room-replacement churn still needs 999 rooms or fewer.
- `PREPARE_ROOMS`: rooms that connect and join at the same time before the
  measurement starts (default 1). A sweep sets it so that a large room
  count starts in seconds.
- `SOURCE_ADDRS`: comma-separated local addresses that peers bind
  round-robin. One source address gives one ephemeral-port range toward
  the server (about 28,000 connections with the Linux default range).
- `ENDPOINT=wss://<host>:<port>` with `TLS_CA_FILE=<PEM>`: peers and the
  metrics scrape trust only the certificates in that file. The server's
  certificate must name the endpoint host.
- `WORKERS`: generator Tokio workers (default 4). Set it to the generator
  host's vCPU count.
- `PLANNED_RECORD_BUDGET`, `RAW_EVENT_BUDGET_BYTES`, and
  `SENDER_PAYLOAD_BUDGET_BYTES`: raise them on a generator host with the
  memory for the cell. The runner refuses a run that does not fit before
  it connects.
- `PAYLOAD_MODEL` (`static`, `browser` or `active`; #2058): each sender
  sends game-like frames from `tests/capacity_runner/game_model.rs` instead
  of a ledger payload. The host sends snapshots and a loot table; every
  sender sends states and events. Each role sends at the mean rate of its
  frames, so `RATE_PER_SENDER`, `PAYLOAD_BYTES` and `PAYLOAD_SHAPE` do not
  apply. The run needs `ENCODING=v3-compact` and jittered sends. Each
  receipt must carry the bytes of its own send, and `summary.json` adds
  `room_rates`: frames, application bytes and encoded body bytes per
  room-second in each direction for the measured window. Each payload is
  one MessagePack `bin` value (2-5 bytes of header) that holds the frame,
  with the send sequence in the frame's first 8 bytes.
- `PAYLOAD_CORPUS` (a path; #2058): replays a captured session instead of
  model frames, with the same needs as `PAYLOAD_MODEL`. The capture is a
  JSONL file with one WebSocket message per line (`t`, `conn`, `dir`, `op`
  and `hex`); see `tests/capacity_runner/corpus.rs`. Each captured
  connection's client binary messages are one track, and player `p` sends
  track `p % tracks` in order, at the track's mean rate, from the start
  again at its end. `PAYLOAD_CORPUS_EXCLUDE_TAGS` (comma-separated) skips
  messages by tag, for example test-only diagnostics frames. The config
  records the file's SHA-256 and its tracks, so replay needs no file and a
  changed file refuses the run. Captures are local: never commit one or
  use one in CI.
- `CODEC` (`none`, `zstd` or `zstd_stream`; #2058): each compact frame
  carries a codec section, and its body is the compressed payload (see
  "Game-data codecs" in `docs/protocol.md`). Every recipient decodes every
  body, and the oracle checks that each decoded payload has the digest of
  its send. A spawned server gets `protocol.enable_game_data_codecs`; an
  external one needs it on (the default since #2051).
  `zstd_stream` needs `CLASS=reliable` and no churn. Its state is large:
  about 1 MiB per sender for the encoder and 320 KiB per sender at each
  recipient for a decoder, so `SENDER_PAYLOAD_BUDGET_BYTES` must cover
  `rooms × (players × 1 MiB + players × (players − 1) × 320 KiB)`.

A server that the runner spawns raises its connection, room, and
player-count limits to the runner's own limits. An external server needs
the same in its config:

```json
{
  "security": { "max_connections": 1000000, "max_connections_per_ip": 1000000 },
  "server": { "max_rooms": 1000000, "max_rooms_per_game": 1000000 },
  "protocol": { "max_players_limit": 255 },
  "rate_limit": { "max_room_creations": 1000000 }
}
```

The server and generator hosts also need an open-file limit above the
connection count (`ulimit -n`).

## Slices

### #2015 capacity runner

Delivered the runner settings above. The slice also listed several generator
processes with merged results, sampled latency for large rooms, server memory
sampling through host evidence, and a sweep driver. These moved:

- One generator process binds several source addresses and sets `WORKERS`
  to its host's vCPUs. Several processes come back only if #2016 shows a
  generator at its limit before the server.
- At the #2014 rates and 12 s per run, the default budget of 32 million
  records holds about 11,000 G2 rooms, 2,000 G8 rooms, 130 G32 rooms, and
  16 G128 rooms. A generator host with more memory raises the budget
  instead of sampling.
- The AWS harness samples server RSS, `/proc/net/sockstat`, and CPU from the
  server host, as in #1921, and drives each sweep. It lives in the session's
  `progress/` folder, and this record gives its method.

### #2016 baseline and attribution

Window 11 (2026-12-13, us-west-1a). Servers: a t4g.micro (2 vCPU, 1 GiB,
unlimited) and a c7g.xlarge (4 vCPU, 8 GiB), Amazon Linux 2023. Generators:
a c7g.2xlarge with 3 source addresses and a c7g.4xlarge with 5. Each run
starts a fresh server process. The server is the v0.16.2 aarch64 release
with its own TLS (ECDSA P-256). The runner is the release build of
`f2703f7f`. The sweep rule and binaries are registered on #2016.

#### Games per server (v0.16.2)

Every limit is a p99 trip. Two overloaded runs above a limit (c7g.xlarge
G16 at 99 rooms, and one profiling run) ended with deliveries still
outstanding. No GI run reached the memory limit. At every trip, generator
CPU was 15% or less of its host, and the generators sent on schedule: the
largest send lag in a tripping run was 29 ms, and the runner marks a run
invalid above 250 ms. These checks do not show a limit on one generator
core or in the generators' receive path. Server CPU is measured over the
10 s measurement phase only.

| Cell | t4g.micro rooms (connections) | c7g.xlarge rooms (connections) | Server vCPU at the trip (t4g / c7g) | µs per delivery (t4g / c7g) | KB per connection, RSS plus TCP (t4g / c7g) |
| --- | --- | --- | --- | --- | --- |
| G2 | 281 (562) | 674 (1,348) | 1.64 / 2.79 | 39.3 / 31.7 | 108 / 95 |
| G4 | 185 (740) | 506 (2,024) | 1.92 / 3.62 | 20.9 / 18.4 | 104 / 93 |
| G8 | 82 (656) | 255 (2,040) | 1.75 / 3.80 | 12.4 / 12.5 | 109 / 95 |
| G16 | 30 (480) | 79 (1,264) | 1.94 / 3.80 | 8.0 / 8.7 | 123 / 105 |
| G32 | 10 (320) | 26 (832) | 1.37 / 3.80 | 4.2 / 5.6 | 137 / 113 |
| G64 | 5 (320) | 13 (832) | 0.84 / 2.01 | 3.2 / 3.3 | 138 / 116 |
| G128 | 1 (128) | 3 (384) | 0.92 / 1.43 | 2.6 / 2.0 | 211 / 152 |
| GI | 313 (2,504) | 782 (6,256) | 0.27 / 0.53 | 12.1 / 10.9 | 94 / 87 |

- The c7g.xlarge holds 2.4 to 3.1 times the t4g.micro's rooms.
- G64 and G128 trip with cores idle. G2 on the c7g.xlarge trips at 2.8 of
  4 vCPU.
- GI trips on the burst at the start of each second. With tick-aligned
  sends, each room's phase is below a tenth of the send period, so every
  GI room sends within the first 100 ms of each second. At 344 rooms the
  t4g.micro gets about 19,000 deliveries in those 100 ms: at 12.1 µs each,
  about 230 ms of CPU, more than its 2 vCPU give in 100 ms.
  Average CPU is low (0.27 vCPU), and memory is at 36% of the limit.
- The release is built with a trained PGO profile. A local release build
  of the same source without PGO holds 9% to 13% fewer rooms in five of the
  six cells of the next section (the same in t4g.micro G2), and costs 10% to
  31% more CPU per delivery. The A and B arms of a lever slice must be built
  the same way.

#### Serialization

Step 4 compares two local release builds of `f2703f7f` with `--features
tls`: unchanged, and with the relay limiter's two checks removed. The
diagnostic removes the calls to `check_relay_bytes` and
`check_room_relay_bytes` in `src/server/game_data.rs`. `src/rate_limit.rs`
defines the two checks, which take write locks on two server-wide
`tokio::sync::RwLock` maps. The second build is a diagnostic only. Both
builds use the same toolchain and flags and no PGO profile (sha256
`7ae15bd8e5485049...` and `06f3d17c5d6c62ce...`, registered on #2016), so
PGO is not a difference between them.

| Host | Cell | Unchanged rooms | Without the limiter | Change | µs per delivery (unchanged → without) |
| --- | --- | --- | --- | --- | --- |
| t4g.micro | G2 | 281 | 440 | +57% | 51.6 → 36.9 |
| t4g.micro | G8 | 71 | 141 | +99% | 14.6 → 11.0 |
| t4g.micro | GI | 275 | 357 | +30% | 15.1 → 10.5 |
| c7g.xlarge | G2 | 592 | 1,449 | +145% | 37.8 → 22.2 |
| c7g.xlarge | G8 | 224 | 399 | +78% | 13.8 → 7.8 |
| c7g.xlarge | GI | 711 | 1,182 | +66% | 12.1 → 6.4 |

A run is valid only when every scheduled delivery arrives, and the limiter
does not relay a frame that it rejects. So the unchanged build rejected no
frame in any passing run, and the diagnostic build relays the same frames
with no added error frames. The change is the combined effect of removing
the two checks: their own CPU and the wait for their locks. The #2017 A/B
keeps the checks and removes only the server-wide locks.

The limiter's own frames are 0.1% to 1.3% of server CPU, and tokio's lock
semaphore 0.6% to 2.5%. The cost is in the queue behind the lock: tasks
that wait for a fair lock hand-off, extra wakeups, and less batching. A CPU
profile does not show it. In G2 and G8 without the limiter, the server
reaches its CPU limit (1.9 of 2 and 3.8 of 4 vCPU) before p99 trips.

#### CPU attribution

One `perf record --all-user` run per cell at its games-per-server count,
with a symbolized build of the same source (`profiling` profile with
`tls`), bucketed by `scripts/perf_cpu_buckets.py`. The profiling build has
no PGO profile, like the step-4 builds; the PGO release uses 10% to 31%
less CPU per delivery, so its shares can differ. Shares are of server CPU;
the kernel share is `stime`. A profile covers the whole run, so cells
with many connections include their TLS handshakes.

| Host | Cell | Kernel | Locks and atomics | tungstenite | tokio scheduler and timer | Other | TLS (stack) | Outbound queue (stack) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| t4g.micro | G2 | 52.4 | 12.1 | 5.0 | 5.7 | 19.4 | 4.8 | 2.0 |
| t4g.micro | G4 | 39.5 | 14.8 | 7.7 | 7.3 | 22.0 | 7.1 | 3.5 |
| t4g.micro | G8 | 41.7 | 15.6 | 8.5 | 8.8 | 20.3 | 7.5 | 3.7 |
| t4g.micro | G16 | 44.0 | 14.1 | 8.3 | 7.7 | 21.8 | 6.8 | 4.5 |
| t4g.micro | G32 | 43.2 | 14.7 | 9.7 | 7.8 | 21.2 | 7.5 | 5.0 |
| t4g.micro | G64 | 38.8 | 17.0 | 12.8 | 5.9 | 20.1 | 10.1 | 6.8 |
| t4g.micro | G128 | 34.1 | 20.5 | 14.3 | 4.8 | 21.3 | 10.9 | 8.9 |
| t4g.micro | GI | 36.4 | 10.5 | 5.9 | 9.2 | 16.2 | 16.5 | 2.6 |
| c7g.xlarge | G2 | 49.8 | 16.1 | 4.2 | 7.5 | 16.7 | 4.2 | 2.0 |
| c7g.xlarge | G4 | 43.3 | 19.0 | 5.9 | 9.8 | 14.4 | 5.6 | 3.2 |
| c7g.xlarge | G8 | 42.5 | 21.0 | 6.8 | 11.6 | 13.2 | 6.2 | 3.8 |
| c7g.xlarge | G16 | 44.9 | 20.6 | 6.6 | 12.6 | 11.8 | 5.6 | 4.2 |
| c7g.xlarge | G32 | 38.6 | 23.6 | 7.5 | 14.0 | 12.9 | 6.0 | 5.6 |
| c7g.xlarge | G64 | 36.8 | 23.9 | 9.3 | 11.4 | 13.9 | 7.1 | 6.3 |
| c7g.xlarge | G128 | 28.0 | 28.6 | 12.9 | 8.6 | 16.7 | 9.0 | 8.3 |
| c7g.xlarge | GI | 42.1 | 13.5 | 4.6 | 11.1 | 11.0 | 11.7 | 2.1 |

- Kernel, Locks and atomics, tungstenite, tokio scheduler and timer, and
  Other are exclusive buckets of `perf_cpu_buckets.py`. With the buckets
  not shown (serde_json, allocation and memcpy, clock reads, socket stubs,
  tracing), each row sums to 100%. The two (stack) columns count samples
  whose stack contains the pattern, so they overlap the buckets and are not
  added to them.
- serde_json is 0.7% to 4.4% in every cell.
- Outlined aarch64 atomic helpers (`__aarch64_cas4_acq`,
  `__aarch64_ldadd8_relax`, and others) are 9% to 32% of server CPU. In the
  G2, G8, and G128 profiles their callers are the connection loop and
  batching, per-message timers (`Sleep::poll`, `TimerEntry::drop`),
  per-recipient delivery (`DeliverySender::try_send_delivery`, 9.8% of user
  samples in G128 on the c7g.xlarge), and the `SplitSink` lock between a
  socket's halves.

#### Memory per connection

A local heaptrack run (aarch64, the server's own TLS, 1,000 GI rooms, 8,000
connections) peaks at 87 KiB of heap per connection, which is nearly all of
RSS:

| Owner | KiB per connection |
| --- | --- |
| The connection's state machine (`handle_socket_owned`, spawned at `src/websocket/connection.rs:1327`) | 39.4 |
| WebSocket read buffer (`read_buffer_size(16 * 1024)`, `src/websocket/handler.rs:308`) | 16.0 |
| The connection's other task futures | 10.3 |
| rustls | 5.6 |
| Outbound queue and channels | 4.7 |
| Room maps, reconnection record, write path, and the rest | 11.0 |

The t4g.micro has 932 MB of memory, and the GI memory limit is 75% of it,
699 MB. At 100 KB per connection, 699 MB holds about 7,000 connections. No
cell came near it.

#### Decision

No lever slice closes: each target is 5% or more of server CPU in at least
one cell, and the limiter's diagnostic build raises the room count by 30% to
145% in every measured cell. Order by measured share:

1. #2017 (server-wide locks): +30% to +145% games without the limiter.
2. #2022 (io_uring): the kernel is 28% to 52% of server CPU.
3. #2018 (per-message bookkeeping): atomic helpers and timer resets in the
   connection loop.
4. #2020 (large-room fan-out): in G32 to G128, tungstenite is 7.5% to
   14.3% and outbound-queue stacks 5.0% to 8.9%, and large rooms trip with
   cores idle.
5. #2023 (kernel TLS): TLS is 4.2% to 16.5%.
6. #2019 (per-connection tasks and memory): the tokio scheduler and timer
   are 4.8% to 14%; memory does not limit any cell.
7. #2021 (room-per-core scheduling): after #2017.

This result and the order are for the registered method, a build without
PGO. They are provisional for the PGO release, because a share in a build
without PGO does not bound the same share with PGO. After #2017, profile the
cells again at their new limits, with a PGO build (`scripts/pgo-train.sh`
and `scripts/pgo-build.sh`), before the next lever starts. Removing the lock
changes batching and wakeups. The new profile sets the order of the
remaining levers, and a lever whose target is less than 5% of server CPU in
every cell of that profile goes through the gate rule again before its slice
starts.

### #2017 server-wide locks

Before #2017, each relayed frame took server-wide locks:

- write locks on the relay limiter's two `tokio::sync::RwLock` maps (per
  player and per room);
- the routing gate directory's global mutex;
- read locks on the global room-member and client maps.

PR #2028 changes these:

- The limiter's windows and the gate directory are sharded maps
  (`DashMap`). A check locks only its own shard, for a short synchronous
  step.
- Each room's routing gate keeps a snapshot of the room's recipients. The
  first relay after a route change builds it, and every route change clears
  it. Every route change holds the room's gate for writing, so a relay never
  reads a stale snapshot.

Limits, windows, and delivery order do not change.

#### A/B (window 12)

Window 12 (2026-12-13 to 2026-12-14, us-west-1a) used the window-11 host
types and harness. Arm A is the step-4 unchanged build (`f2703f7f`, sha256
`7ae15bd8e5485049...`). Arm B is `a52f791c`, the head of #2028, built the
same way (sha256 `ce8aa69bdc626793...`). Neither build has a PGO profile.
Each arm swept G2, G8, and G32 on its own, by the rule registered on #2017:

- Both arms start at the counts registered on #2017 (in G2 and G8, the
  step-4 unchanged games).
- An arm steps up by at most 10% while it holds, and stops at the first
  count it trips.
- The two arms' runs interleave in rounds of A B B A A B.

| Host | Cell | Arm A games | Arm B games | Change | p99 ms at games (A / B) | Server vCPU at games (A / B) |
| --- | --- | --- | --- | --- | --- | --- |
| t4g.micro | G2 | 281 | 449 | +60% | 36.8 / 46.3 | 1.75 / 1.95 |
| t4g.micro | G8 | 71 | 135 | +90% | 38.2 / 44.3 | 1.24 / 1.70 |
| t4g.micro | G32 | 9 | 20 | +122% | 40.2 / 43.2 | 0.98 / 1.63 |
| c7g.xlarge | G2 | 592 | 1,391 | +135% | 45.9 / 46.3 | 2.69 / 3.88 |
| c7g.xlarge | G8 | 224 | 393 | +75% | 44.7 / 41.2 | 3.55 / 3.24 |
| c7g.xlarge | G32 | 23 | 68 | +196% | 42.3 / 47.7 | 2.94 / 3.71 |

- All 225 runs are valid, and every trip is a p99 trip. Arm A held each
  start count and tripped at the next step.
- At every trip, generator CPU was 13% or less of its host, and the largest
  send lag was 54 ms.
- At arm A's games count, arm B uses 16% to 31% less CPU per delivery on
  the t4g.micro, and 33% to 62% less on the c7g.xlarge.
- The step-4 diagnostic build, without the limiter's checks, held 440, 141,
  1,449, and 399 rooms in G2 and G8. Arm B keeps the checks and holds 449,
  135, 1,391, and 393. So almost all of the cost that step 4 removed was
  the server-wide locks, not the checks' own work.

Arm B holds more games in every cell on both hosts and fewer in none, so
the change is accepted (#2028, `43d173fc`).

### Post-#2017 re-baseline (PGO)

Releases ship with a PGO profile (#1931). So after #2028, window 12 swept
every cell again with a release PGO build of `43d173fc` (sha256
`4157ed09f7ea2659...`). The build used `scripts/pgo-train.sh` and
`scripts/pgo-build.sh` on an aarch64 host, and its profile covers every
server function. The runs used the #2016 sweep rule. All 158 runs are
valid, and every trip is a p99 trip. Generator CPU was at most 1.33 of 8
and 2.32 of 16 vCPUs, and the largest send lag was 69 ms.

| Cell | t4g.micro v0.16.2 | t4g.micro now | Change | c7g.xlarge v0.16.2 | c7g.xlarge now | Change |
| --- | --- | --- | --- | --- | --- | --- |
| G2 | 281 | 493 (986 conn.) | +75% | 674 | 1,530 (3,060 conn.) | +127% |
| G4 | 185 | 280 (1,120 conn.) | +51% | 506 | 792 (3,168 conn.) | +57% |
| G8 | 82 | 148 (1,184 conn.) | +80% | 255 | 432 (3,456 conn.) | +69% |
| G16 | 30 | 60 (960 conn.) | +100% | 79 | 194 (3,104 conn.) | +146% |
| G32 | 10 | 22 (704 conn.) | +120% | 26 | 68 (2,176 conn.) | +162% |
| G64 | 5 | 8 (512 conn.) | +60% | 13 | 24 (1,536 conn.) | +85% |
| G128 | 1 | 2 (256 conn.) | +100% | 3 | 5 (640 conn.) | +67% |
| GI | 313 | 431 (3,448 conn.) | +38% | 782 | 1,345 (10,760 conn.) | +72% |

The v0.16.2 release is also PGO-built (#2016), so both columns are PGO
builds. Each change measures the server changes since v0.16.2, mainly those
of #2028. The two profiles were trained differently (the release workflow
against `scripts/pgo-train.sh` on one host), so a small part of each change
can come from the profile.

#### Attribution (t4g.micro, PGO)

A diagnostic run at each cell's games count recorded `perf` call graphs of
a `profiling` PGO build (sha256 `3be947fe020fcbc8...`). That build has its
own profile, because a `release` profile does not match a `profiling`
build. Inclusive shares of server CPU:

| % of server CPU | G2 | G8 | G32 | G128 | GI |
| --- | --- | --- | --- | --- | --- |
| Kernel | 42 | 37 | 32 | 30 | 38 |
| Connection loop | 32.5 | 26.3 | 26.1 | 22.4 | 14.6 |
| Coalesced writer | 6.2 | 13.0 | 22.0 | 28.0 | 5.2 |
| Fan-out | 7.1 | 9.8 | 15.0 | 18.4 | 3.4 |
| TLS record crypto | 3.5 | 4.9 | 8.2 | 9.9 | 2.6 |
| TLS handshake | 1.2 | 1.7 | 1.1 | 0.8 | 12.6 |
| Arc reference counts (leaf) | 4.2 | 5.5 | 7.9 | 10.3 | 3.7 |
| Mutex lock and unlock (leaf) | 4.9 | 5.5 | 6.0 | 7.1 | 3.6 |
| malloc and free | 3.7 | 3.6 | 3.1 | 2.3 | 7.5 |
| JSON parse and encode | 2.9 | 1.8 | 1.4 | 1.3 | 3.3 |
| tracing | 0.4 | 0.4 | 0.3 | 0.3 | 3.8 |

- The generic aarch64 build calls an outlined helper (`lse.S`) for each
  atomic operation. These helpers have 23% of samples in G2 and 27% in
  G128.
- Separate kernel-sampled runs split the kernel time (as a share of all
  samples of those runs, G2 / G32 / GI). They are other runs than the
  table's, so they do not split its kernel row: the four items below are
  37.2%, 37.3%, and 28.9% of their runs' samples.
  - network softirq outside a syscall: 15.6 / 18.7 / 16.5%;
  - `writev`: 12.3 / 15.5 / 9.6%;
  - `recvfrom`: 7.1 / 2.5 / 2.3%;
  - `epoll_pwait`: 2.2 / 0.6 / 0.5%.
- The NIC sends about 1.03 packets per delivery in G2. In G128, the server
  receives 8.1 packets per send, most of them client ACKs.

The new order for #2014 ranks each lever by the t4g.micro share that it
can change, with the small-room cells first, because they are the most
common shapes:

1. #2018: the connection loop (22% to 33% inclusive), which holds most of
   the atomic helper calls.
2. #2020: the fan-out and the coalesced writer, which grow with the room
   size (37% in G32 and 46% in G128).
3. #2022: io_uring, which can change only the syscall part of the kernel
   time (`writev` and `recvfrom`). The softirq part goes to #2040.

### #2018 per-message bookkeeping

PR #2044 cuts the atomic operations and timer work that each relayed
message paid:

- The receive side uses one `AtomicWaker` instead of a notifier.
- The sojourn watcher waits on its own timer instead of waking per message.
- A capacity notification fires only when a task waits for it.
- The inbound idle deadline is re-armed in place, not replaced.
- Delivery statistics are gated, and the relay stamp's epoch check is
  fused into one read.

Arm A is `pgo` (`4157ed09f7ea2659...`, the PGO build of the #2017 head).
Arm B is `pgo2018` (`8ca3c2dbc581de7d...`, the PGO build of the #2044 head).
Each arm swept G2, G4, and G8 on both hosts, by the rule registered on #2018
(`ab-sweep2.py`, A B B A A B).

| Host | Cell | Window | Arm A games | Arm B games | CPU per delivery, A / B (at A's games unless the row names a count) |
| --- | --- | --- | --- | --- | --- |
| c7g.xlarge | G2 | 12 | 1,530 | 1,683 (+10%) | 21.08 / 21.31 µs |
| c7g.xlarge | G4 | 12 | 792 | 871 (+10%) | 13.42 / 12.64 µs |
| c7g.xlarge | G8 | 12 | 432 | 475 (+10%) | 6.86 / 6.37 µs |
| t4g.micro | G2 | 12 | 493 | 493 | 32.70 / 32.88 µs |
| t4g.micro | G4 | 12 | 280 | 280 | 18.93 / 17.68 µs |
| t4g.micro | G8 | 13 | 135 | 148 (+10%) | 10.67 / 9.75 µs (at 148 rooms, because B did not run at 135) |

- In window 12, the t4g.micro's G8 sweep ran after its network allowance
  ran out (see #2039 below), so both arms held only 24 rooms. That cell
  measured the shaped network, not the builds. As the registration allows,
  G8 ran again in window 13 on a new t4g.micro, before any other load on
  it, with no allowance event.
- Every run that decided a count is valid, and every trip is a p99 trip.
  Generator CPU stayed at most 2.4 of 16 vCPUs (c7g.xlarge) and 1.34 of 8
  (t4g.micro), and the largest send lag was 39 ms.
- Arm A's window-13 G8 games (135) are below the window-12 G8 baseline
  (148). Arms are compared only within one window.

Arm B holds more games in t4g.micro G8 and in every c7g.xlarge cell, and
fewer in none, so the change is accepted (#2044, `7cd3b950`).

### #2043 inline LSE atomics (experiment)

The generic aarch64 release build calls an outlined helper in `lse.S` for
each atomic operation. On the t4g.micro, these helpers have 23-27% of
samples. #2043 tested whether the call is the cost. Arm B (`pgolse`, sha256
`471242b0d07affc4...`) is the same PGO release build with LSE atomics
inline. Arm A is `pgo` (`4157ed09f7ea2659...`). Both arms swept G2, G32,
and G128 on both hosts, by the rule registered on #2043.

| Host | Cell | Arm A games | Arm B games | CPU per delivery at A's games (A / B) |
| --- | --- | --- | --- | --- |
| t4g.micro | G2 | 493 | 493 | 32.86 / 32.84 µs |
| t4g.micro | G32 | 24 | 24 | 3.76 / 3.71 µs |
| t4g.micro | G128 | 2 | 2 | 2.60 / 2.48 µs |
| c7g.xlarge | G2 | 1,530 | 1,530 | 21.07 / 21.04 µs |
| c7g.xlarge | G32 | 68 | 68 | 2.45 / 2.43 µs |
| c7g.xlarge | G128 | 5 | 5 | 1.49 / 1.49 µs |

- All 78 runs are valid, and every trip is a p99 trip. Each generator
  stayed below 70% of its host, and the largest send lag was 55 ms.
- Games are equal in every cell, and CPU per delivery differs by less than
  5%. The experiment rule asks for 15% more games in a t4g.micro cell, so
  the experiment is rejected. Releases stay generic aarch64.
- Inlining the same instructions saves nothing measurable. So the helper
  samples mark where the atomic operations are, not a cost of the call. The
  lever is fewer atomic operations and the cache-line transfers that come
  with them.

### #2039 host choice (games per dollar)

Window 12 swept G2, G8, G32, and GI with the PGO build `pgo` on five more
Graviton hosts, by the #2016 sweep rule (12 s runs). All runs are valid.
Prices are us-west-1 on-demand for 730 hours. In unlimited mode, a
t4g.micro at full CPU pays $0.04 for each vCPU-hour above its 10% baseline.

| Host | $/month | G2 | G8 | G32 | GI | G2 games per $10/month |
| --- | --- | --- | --- | --- | --- | --- |
| t4g.micro | 7.30 idle; 59.86 at full CPU | 493 | 148 | 22 | 431 | 82.4 |
| c6g.medium | 30.95 | 344 | 103 | 16 | 269 | 111.1 |
| c7g.medium | 32.92 | 592 | 162 | 25 | 422 | 179.8 |
| c8g.medium | 36.21 | 539 | 148 | 25 | 422 | 148.9 |
| c7g.large | 65.77 | 772 | 211 | 38 | 651 | 117.4 |
| c8g.large | 72.34 | 965 | 280 | 44 | 815 | 133.4 |
| c7g.xlarge | 131.55 | 1,530 | 432 | 68 | 1,345 | 116.3 |

A sustained test ran 60 s runs back to back for 60 minutes at the 12 s
games:

- The t4g.micro held 493 G2 rooms (40 of 41 runs passed) at 214 Mbit/s
  out, with no `bw_out_allowance_exceeded` event.
- The c7g.medium held 592 G2 rooms (36 of 39 runs passed).
- GI on the t4g.micro tripped three runs in a row at 431 after 36 minutes,
  with steady CPU and traffic. The sweep that followed held 428.

So the 12 s games hold for at least 60 minutes, within one sweep step.

Later in the window, the t4g.micro's outbound bandwidth allowance ran out
(05:02 UTC, after about 5 hours of mixed load, including 60 minutes at
214 Mbit/s). `bw_out_allowance_exceeded` rose from 86 to 8.8 million in 48
minutes, and the host then sent about 85-90 Mbit/s. At that rate, G8 holds
24 rooms (measured), and at the measured bytes per delivery G2 holds about
197 and G32 about 1. So a t4g.micro's 12 s games in G2-G32 are burst
capacity. Its sustained capacity for live rooms is bound by its network.

Egress at $0.09/GB costs 75 to 1,350 times as much as compute for an active
room: G2 sends 458 bytes per delivery of a 256-byte payload, about $13 per
room-month. Under sustained load, the c7g.medium gives the most games per
dollar. The t4g.micro gives the most for idle and lobby rooms, which stay
near its CPU baseline and its network allowance. The full result and the
correction are on #2039.

### #2048 sustained network games

The owner decided (2026-12-14) that #2014 also counts the t4g.micro's
sustained network limit, and that fewer bytes on the network is a goal of
its own. Sustained games of a cell are the lower of games per server and
network games: the sustained rate divided by the bytes per room-second, in
whichever direction gives fewer rooms.

Window 13 measured this on a new t4g.micro with `pgo`:

- **Sustained rate.** iperf3 in both directions ran at 5.09 Gbit/s out and
  about 4.1 Gbit/s in for about 5 minutes. Then both directions fell to a
  flat 64 Mbit/s (63.84 out, 64.26 in). Above that rate, the burst
  allowance held about 187 GB outbound and 144 GB inbound. The ENA
  `allowance_exceeded` counters also rise at the 5 Gbit/s burst peak, so
  they do not show when the allowance runs out.
- **Model check.** Continuous runs on the shaped host trip at 1.25 times
  the network games (G8 23 rooms, G2 185 rooms), with
  `bw_out_allowance_exceeded` rising. They pass at 0.9 times (G8 16, G2
  133), with no allowance event. Window 12's 85-90 Mbit/s estimate came
  from short runs with idle gaps between them, which refill part of the
  allowance.

Bytes per outbound delivery of a 256-byte payload, by layer (v3 JSON):

| Cell | Envelope | WebSocket + TLS | TCP/IP | Total (NIC) |
| --- | --- | --- | --- | --- |
| G2 | 109.3 (24%) | 16.8 | 62.2 (14%) | 446.7 |
| G8 | 109.2 (28%) | 9.8 | 15.5 | 391.3 |
| G32 | 109.9 (29%) | 5.9 | 3.2 | 375.3 |
| G128 | 108.1 (29%) | 5.4 | 1.3 | 371.3 |

Each flush is already one TLS record (22 bytes divided by 1.7 to 15.7
frames per flush).

| Cell | Games per server (12 s) | Sustained games |
| --- | --- | --- |
| G2 | 493 | 148 |
| G4 | 280 | 54 |
| G8 | 148 | 18 |
| G32 | 22 | 1 |
| G128 | 2 | 0 |
| GI | 428 | 391 |

So once the allowance is gone, live rooms on a t4g.micro are bound by its
network at 12-30% of their 12 s games in G2-G8. The payload is the
largest share of the bytes per delivery (57-69%), but its lever (#2051)
needs a corpus of real payloads first. So the order of work is the
envelope (24-29%: #2042, then #2049), the payload (#2051), the per-message
overhead (#2050), and all relay bytes (#2052). #2048 has the full
result.

### #2042 v3 MessagePack frames

The server already relays game data as v3 MessagePack (`game_data_format:
message_pack`), and PR #2053 taught the capacity runner to send and check
it (`v3-msgpack`). Window 14 compared the two encodings on a new
t4g.micro, with the same server build (`pgo2018`) in both arms: arm A
`v3-json`, arm B `v3-msgpack`. G4 is left out because its float-heavy
payload shape has no MessagePack ledger.

Bytes per delivery (outbound) and per send (inbound), medians of 3 runs
per arm at the #2048 sustained counts:

| Cell | Frame body, out | NIC out per delivery | Below TLS, in | NIC in per send |
| --- | --- | --- | --- | --- |
| G2 (148 rooms) | 364.9 → 333.5 | 462.8 → 431.6 | 322.0 → 286.0 | 387.5 → 351.6 |
| G8 (18 rooms) | 364.6 → 332.5 | 390.3 → 358.4 | 322.2 → 286.2 | 477.3 → 441.4 |
| GI (391 rooms) | 363.3 → 332.0 | 345.2 → 317.9 | 322.2 → 286.2 | 418.6 → 387.7 |

The server's envelope drops by 31-32 bytes (to about 77 bytes), and the
client's by 36 bytes. WebSocket and TLS bytes do not change.

| Cell | Games (12 s), A → B | Network games, A → B | Sustained games, A → B |
| --- | --- | --- | --- |
| G2 | 542 → 596 (+10%) | 143 → 154 | 143 → 154 (+7.7%) |
| G8 | 162 → 162 | 18 → 19 | 18 → 19 (+5.6%) |
| GI | 517 → 517 | 412 → 448 | 412 → 448 (+8.7%) |

- By the #2014 rule, B's network games are higher in every cell: each B
  run has fewer bytes than each A run, in both directions, by 6.8% to 9.3%
  at the median.
- Every run is valid, and every trip is a p99 trip. These games are above
  the #2048 baseline because the host and the build differ. Arms are
  compared only within one window.
- The binary path has no cost that the JSON path lacks, so #2042 asks for
  no server change. A client that can send binary game data should use
  `message_pack` for its 6-9% more sustained games. Binary game data is
  always `reliable`, so this applies to reliable streams.
- The gain is far below the projection for #2049 (+27% to +39%). The
  MessagePack map still has string keys and a 16-byte UUID, so #2049 stays
  the next bytes lever.
- A small `bw_in_allowance_exceeded` rise (3 to 170) at 150-260 Mbit/s
  voided 5 G2 runs under the registered rule. G2 493 ran 3 times, and all
  18 of its runs passed, so no decision depends on these runs. #2042 has
  the full result.

### #2049 compact relay frames

A compact frame replaces the MessagePack map around a relayed message with a
room-local sender index and varint stamps. Window 15 (2026-12-17) compared
it (arm B, `v3-compact`) with the best format before it (arm A,
`v3-msgpack`), with 256 B payloads and one server build (sha256
`306184a62efabbe9...`).

| t4g.micro cell | Out per room, B/s | Games, A / B | Sustained games, A / B |
| --- | --- | --- | --- |
| G2 | 51,776 → 42,919 (-17%) | 493 / 493 | 154 / 185 (+20%) |
| G8 | 399,651 → 318,704 (-20%) | 135 / 148 | 19 / 25 (+32%) |
| GI | 17,682 → 14,080 (-20%) | 428 / 428 | 428 / 428 |

- **Decision: accepted.** Sustained G2 and G8 games are more than 15% higher,
  and no cell is lower. On the c7g.xlarge, both arms held 1,683 G2 and 475
  G8 rooms. So `protocol.enable_compact_game_data` is on by default (#2075),
  and every SDK requests compact frames.
- The envelope of a relayed message is about 4 B, against about 77 B in the
  MessagePack map. The bytes that the server receives do not change.
- All 90 runs are valid, with exact delivery, and none is void. #2049 has
  the full results.

### #2051 automatic SDK codecs

The SDKs compress game data with `zstd_stream` when the server offers
`game_data_codecs` (#2057). Windows 17 and 18 compared codec frames with
plain compact frames on a capture of real browser play (`PAYLOAD_CORPUS`,
one track per player). Both arms used `v3-compact` and the v0.16.3 server:
arm A `CODEC=none`, arm B `CODEC=zstd_stream`.

Step 1, at the t4g.micro's NIC (medians of 3 runs per arm):

| Cell (rooms) | Out per room, B/s | In per room, B/s | WebSocket bytes per delivery | Network games |
| --- | --- | --- | --- | --- |
| G2 (400) | 20,431 → 5,290 | 20,238 → 5,121 | 376.9 → 21.6 | 390 → 1,508 |
| G8 (32) | 509,528 → 84,939 | 98,031 → 37,284 | 377.6 → 21.6 | 15 → 93 |
| G32 (2) | 9,028,524 → 1,088,602 | 535,869 → 277,124 | 377.6 → 21.6 | 0 → 7 |

| Host | Cell | Games, A → B | Sustained games, A → B |
| --- | --- | --- | --- |
| t4g.micro | G2 | 800 → 880 (+10%) | 390 → 880 (+126%) |
| t4g.micro | G8 | 92 → 111 (+21%) | 15 → 93 |
| t4g.micro | G32 | 4 → 18 | 0 → 7 |
| c7g.xlarge | G2 | 3,200 → 3,520 (+10%) | |
| c7g.xlarge | G8 | 339 → 409 (+21%) | |
| c7g.xlarge | G32 | 10 → 66 | |

- By the #2014 rule, B is accepted: its sustained G2 games are 126%
  higher, no measure is lower in any cell, and every run has exact
  delivery. So `protocol.enable_game_data_codecs` is on by default.
- A message of the capture is about 377 bytes on the wire, and about 22
  bytes in a `zstd_stream` frame: the stream compresses each message
  against the messages before it.
- The server relays codec bodies unchanged, so its CPU per delivery
  barely changes. The gain on a t4g.micro comes from the network: G2 and
  G8 were network-bound in arm A and CPU-bound in arm B.
- Each `zstd_stream` sender keeps an encoder (about 1 MB), and each
  recipient a decoder (about 311 KB) per sender. A G32 generator room
  took about 480 MB. Window 17's c7g.xlarge G32 trip was the generator
  running out of memory, so window 18 reran that sweep on a generator
  with 128 GiB (the c7g.xlarge G32 row is window 18's).
- #2051 has the full results.

### #2050 per-tick batching

A codec frame can carry a batch: the messages of one engine tick in one
frame and one compressed body (the B bit, see "Game-data codecs" in
`docs/protocol.md`). The SDKs make batching a setting, off by default.
Window 18 compared per-tick batches with one frame per message. The
capacity runner replayed the same capture of browser play as #2051. Both
arms used `v3-compact`, `zstd_stream` and the v0.16.3 server: arm A
`BATCH=none`, arm B `BATCH=ticks`. The runner groups each track into ticks
by capture gaps of at most 2 ms (1.6 and 1.9 messages per tick), and sends
each tick when arm A sends its first message, so both arms send the same
messages at the same times.

Step 1, at the t4g.micro's NIC (medians of 3 runs per arm):

| Cell (rooms) | Out per room, B/s | In per room, B/s | WebSocket bytes per delivered frame | Network games |
| --- | --- | --- | --- | --- |
| G2 (440) | 5,257 → 3,083 | 5,100 → 2,920 | 21.6 → 33.7 | 1,517 → 2,588 |
| G8 (55) | 76,507 → 35,762 | 33,931 → 18,752 | 21.7 → 33.7 | 104 → 223 |
| G32 (9) | 736,655 → 381,573 | 155,681 → 84,580 | 24.1 → 39.9 | 10 → 20 |

| Host | Cell | Games, A → B | Sustained games, A → B |
| --- | --- | --- | --- |
| t4g.micro | G2 | 968 → 968 | 968 → 968 |
| t4g.micro | G8 | 111 → 122 (+10%) | 104 → 122 (+17%) |
| t4g.micro | G32 | 19 → 20 | 10 → 20 |
| c7g.xlarge | G2 | 3,520 → 3,872 (+10%) | |
| c7g.xlarge | G8 | 409 → 449 (+10%) | |
| c7g.xlarge | G32 | 66 → 72 (+9%) | |

- By the #2014 rule, B is accepted: its sustained games are 17% higher in
  G8 and twice A's in G32, no measure is lower in any cell, and every run
  has exact delivery.
- Batching cuts the bytes the server sends per room by 41% to 53%, and
  the bytes it receives by 43% to 46%: a batch frame removes the frame
  and WebSocket overhead of all but one message of its tick, and its
  messages compress together.
- G2 on a t4g.micro gains no games: there, CPU limits both arms before the
  network does.
- A batched message waits for the end of its tick, at most one engine
  frame. The runner measures latency from the tick's send time, so this
  wait is not in the figures. Batching stays off by default, and the SDK
  docs recommend `PerTick` for games that can take that wait.
- #2050 has the full results.

### #2052 peer-to-peer offload and datagram transport (assessment)

An assessment with numbers and no code change. Window 17's byte runs
(arm B: `v3-compact`, `zstd_stream`, no batching) split a default G2
delivery on the t4g.micro by the server's socket counters and the NIC's
byte and packet counters (3 runs of about 198,000 deliveries):

| Part of one delivery | Bytes | Share |
| --- | --- | --- |
| Application frame | 21.6 | 17% |
| WebSocket and TLS headers, and other server frames in the same writes | 32.6 | 25% |
| Ethernet, IPv4 and TCP headers (66 B × 1.13 packets) | 74.5 | 58% |
| Total at the NIC | 128.8 | |

A datagram transport changes only the header part:

| Transport | Overhead of one message alone in a packet |
| --- | --- |
| WebSocket in TLS 1.3 over TCP (today) | 90 B |
| QUIC short header with one DATAGRAM frame (WebTransport) | about 72 B |
| WebRTC data channel to the server (DTLS 1.2) | 107 B |

- QUIC datagrams would cut a default G2 delivery by about 13% to 20%.
  With SDK batching on, CPU limits G2 and G8 on the t4g.micro before the
  network does, and G32 is at both limits. Published data puts QUIC
  server CPU at about twice TLS over TCP. Godot has no WebTransport, and
  Unity's Mono and IL2CPP have no `System.Net.Quic`. So the assessment
  does not recommend a datagram transport to the server.
- Peer-to-peer sessions already exist in protocol v3 (mesh and host
  sessions over WebRTC, with the relay floor as the fallback per pair).
  The server counts what clients report in `TransportStatus`:
  `signal_fish_transport_p2p_established_total` moves when a client
  reports a connected `direct` or `webrtc` path, and
  `signal_fish_transport_relay_fallback_total` when a client reports a
  disconnected path. These are client reports per player, not a server
  measurement of each pair. Only the Godot SDK ships a data channel.
- A model for the CPU part: with a share p of player pairs direct, a
  t4g.micro holds 2.0× today's G2 rooms at p = 0.5 and 3.3× at p = 0.7.
  #2084 measured the memory part. Memory becomes the limit at about
  7,500 connections whatever the room size, which is 3,750 G2 rooms, or
  3.9× the 968 relayed G2 rooms of window 18 (p of about 0.74). G8 and
  G32 grow with 1 / (1 − p) until memory limits them. Published direct
  shares are 70% to over 90%, and lower on mobile networks.
- #2052 has the full assessment, the sources, and the two owner
  decisions it needs (a default session type for small rooms, and SDK
  data channels).

### Window 19 re-profile (compact frames and codecs)

Attribution only, by the method registered on #2014. One profile run per
cell with the `profiling` build of `main` at `be896c4c` (no PGO), at the
window 18 counts, with the corpus payload, `v3-compact` and `zstd_stream`.
Unlike #2016, perf sampled the kernel as well as user space. Shares are of
all server samples in the measured phase (handshakes excluded).

| Bucket (% of server CPU) | t4g.micro G2 / G8 / G32 / G8 per tick | c7g.xlarge G2 / G8 / G32 / G8 per tick |
| --- | --- | --- |
| Kernel: network per packet (softirq, interrupts, ENA driver) | 26.4 / 28.0 / 25.3 / 29.2 | 17.5 / 15.7 / 14.1 / 17.7 |
| Kernel: TCP stack under send and recv | 12.8 / 13.9 / 12.2 / 14.1 | 11.6 / 12.7 / 11.1 / 13.5 |
| Syscall boundary (entry and exit, epoll, futex, user-space socket I/O) | 6.0 / 3.5 / 2.5 / 3.2 | 6.9 / 4.6 / 3.3 / 4.6 |
| Kernel: SELinux hooks | 1.9 / 1.9 / 1.8 / 2.0 | 2.7 / 3.1 / 2.3 / 3.2 |
| Locks and atomics | 12.5 / 13.0 / 14.9 / 12.9 | 20.2 / 21.7 / 26.0 / 20.4 |
| tokio scheduler and timers | 6.9 / 5.7 / 5.0 / 6.3 | 10.0 / 8.8 / 6.8 / 8.9 |
| tungstenite framing and copies | 7.7 / 7.8 / 8.3 / 7.6 | 7.0 / 8.5 / 9.2 / 8.3 |
| Other user code (relay, writer, TLS record crypto, codec) | 23.7 / 23.5 / 27.3 / 22.3 | 21.2 / 21.3 / 24.0 / 20.3 |
| TLS (stack) | 7.2 / 5.8 / 4.9 / 5.7 | 6.9 / 6.4 / 5.2 / 6.9 |

- The rows not shown (kernel scheduler and memory, allocation, clock
  reads, tracing, serde_json) bring each cell to 100%. TLS (stack) counts
  samples whose stack contains rustls or ring, so it overlaps the buckets.
- On the t4g.micro, the kernel is 41% to 47% of server CPU, and the
  largest part is per-packet work outside any syscall. Syscall entry and
  exit, epoll and futex are only 2.5% to 6%.
- With per-tick batches, G8 on the t4g.micro uses 0.87 vCPU at 122 rooms,
  against 1.83 vCPU at 111 rooms without them: 57% less CPU per room.
- tungstenite zeroes its 16 KiB input buffer before each read. This
  `memset` is 1.9% of t4g.micro G2 CPU.
- New lever order by t4g.micro share: #2040 (host network tuning), #2020
  (fan-out: the writer's own code, atomics and queue are 19.1% of G32),
  #2021 (locks and atomics), #2019 (tokio scheduler and timers, and memory
  per connection), #2023 (TLS), #2022 (syscall boundary). No lever is below
  5% in every cell, so none goes through the gate rule. #2014 has the full
  tables.

### #2041 aws-lc-rs (experiment)

With #2083, one build selects the rustls crypto provider at startup. Window
20 swept ring (arm A) against aws-lc-rs (arm B) by the #2014 rule, with the
same build and certificate, and the server log of every run showed its
arm's provider.

| Host | Cell | A: ring | B: aws-lc-rs |
| --- | --- | --- | --- |
| t4g.micro | G2 (corpus, `zstd_stream`) | 968 | 880 |
| t4g.micro | G32 (corpus, `zstd_stream`) | 19 | 19 |
| t4g.micro | GI | 470 | 428 |
| c7g.xlarge | G2 | 3,200 | 3,200 |
| c7g.xlarge | G32 | 66 | 66 |
| c7g.xlarge | GI | 1,430 | 1,430 |

- All 87 sweep runs are valid. B is lower in two t4g.micro cells and 15%
  higher in none, so aws-lc-rs is not accepted. ring stays the default, and
  the `tls-aws-lc-rs` feature stays an opt-in experiment.
- Full handshakes cost 24% less server CPU with aws-lc-rs on the
  t4g.micro (445 → 338 µs) and 3% less on the c7g.xlarge. No #2014 cell
  measures handshakes. #2041 has the reopen condition.

### #2084 near-idle rooms (peer to peer)

Attribution only. Rooms whose players stay connected but send one 256 B
message about every 50 s: the server cost of a room whose game data goes
peer to peer. The pass rule is valid, p99 at most 50 ms, and server RSS
plus kernel socket memory at most 75% of host memory.

- GP2 on the t4g.micro holds 3,750 rooms (7,500 connections) with p99
  under 5 ms and 0.05 vCPU. Memory is the limit: at 3,875 rooms the host
  ran out of memory and stopped answering.
- RSS grows by 83.5 KB per connection, in line with #2016's heaptrack
  split. Kernel socket memory stays at or below 18 MB.
- The host held 3.9 times as many GP2 rooms as relayed G2 rooms (968 in
  window 18). The limits differ: memory for GP2, and CPU for relayed G2.
  The #2052 model put the memory cap at 3,236 rooms.
- The default `security.max_connections` of that version (10,000) was
  above what a t4g.micro held. signal-fish-cloud#1344 caps the origin.
- GP8 holds at least 950 rooms (7,600 connections), the registered
  ceiling, with the server in a 720 MB memory cgroup (window 21). Two of
  the three runs at 950 rooms passed, with p99 31.0 and 36.3 ms. The third
  tripped at 58.0 ms. RSS plus kernel socket memory was 685 to 688 MB,
  against the rule's 699 MB, and RSS grew by 83 KB per connection, as in
  GP2. p99 rose from 4.3 ms at 250 rooms to 31 to 58 ms at 950 rooms, at
  0.05 vCPU.
- So near-idle rooms stop at about 7,500 connections on a t4g.micro,
  whatever the room size, and #2019 (memory per connection) moves up the
  lever order.

### #2040 host network settings (experiment)

Window 21 tested four host settings on the t4g.micro with one server
build (window 20's). Each setting had its own pair of hosts and was
compared with that host's own settings (arm A). Before each run, a script
restored the host's settings, applied the run's arm, and read the state
back.

| Arm B | G2 (corpus, `zstd_stream`) | G8 | G32 |
| --- | --- | --- | --- |
| Fixed interrupt moderation (`irq`) | 800 → 1,064 (+33%) | 111 → 111 | 16 → 19 (+19%) |
| `net.core.busy_poll` and `busy_read` at 50 | 880 → 880 | 101 → 101 | 17 → 18 (+6%) |
| GRO off | 880 → 880 | 111 → 111 | 18 → 19 (+6%) |
| One CPU per TX queue (XPS) | 880 → 968 (+10%) | 101 → 111 (+10%) | 17 → 18 (+6%) |

- `irq` is `ethtool -C <dev> adaptive-rx off rx-usecs 256 tx-usecs 256`.
  By the #2014 experiment rule it is accepted: 33% more G2 games, 19%
  more G32 games, and fewer in no cell. The other three settings gain
  less than 15% in every cell.
- With the fixed 256 µs timer, one ENA interrupt serves about four times
  as many packets (0.073 against 0.287 interrupts per received packet at
  968 G2 rooms). Server CPU per delivered frame falls by 17% in G2, 9% in
  G32 and 3% in G8. The timer adds at most 0.256 ms to a packet in each
  direction.
- 160 of the 162 runs are valid, and every decoded receipt matched its
  send's digest. The two invalid runs, one in each arm, have the same
  signature: the server process used about 1 vCPU instead of 1.7, and
  deliveries were still queued at the end. The cause is not measured. No
  run is void.
- RPS has nothing to spread on the t4g.micro: it has 2 ENA queues for 2
  vCPUs.
- signal-fish-cloud#1345 sets `irq` in the regional origin bootstrap.
  Later t4g.micro windows set it in both arms.

### #2019 per-connection memory

PR #2088 changes two things:

- The writer's deadline and close helpers borrow the write they bound
  instead of storing it. The send task's future falls from 37.8 KB to
  6.2 KB.
- The WebSocket read buffer starts at 4 KiB instead of 16 KiB. A larger
  frame grows the buffer and still arrives whole.

Window 22 swept `main` (arm A) against the PR head (arm B) by the #2014
code-change rule. Both arms set `irq` on the t4g.micro, and GP2 ran with
the server in a 720 MB memory cgroup.

| Host | Cell | A | B |
| --- | --- | --- | --- |
| t4g.micro | GP2 | 3,750 | 6,640 (+77%) |
| t4g.micro | G2 (corpus, `zstd_stream`) | 968 | 1,064 (+10%) |
| t4g.micro | GI | 470 | 470 |
| c7g.xlarge | G2 | 3,200 | 3,520 (+10%) |
| c7g.xlarge | GI | 1,430 | 1,430 |

- The change is accepted: more games in two t4g.micro cells, and fewer in
  no cell on either host. Network games are equal in each t4g.micro cell,
  so sustained games are the same as games per server. Every decoded
  receipt matched its send's digest, and no run is void.
- The t4g.micro's G2 gain is one sweep step, with equal CPU per delivered
  frame (40.1 and 40.7 µs) at 1,064 rooms. GP2 alone decides the change.
- With all 7,505 GP2 connections open, server RSS is 644 MB in A and
  310 MB in B: 85.8 KB and 41.3 KB per connection, base included. B's
  44.5 KB saving is close to the sum of the two changes. B grows by
  36.4 KB per open connection from 7,505 to 13,284 connections.
- When the connections close at the end of a run, RSS rises by about
  5.5 KB per connection in both arms. The server keeps a record of each
  player for reconnection. The memory rule uses this peak.
- A trips at 4,125 rooms: the kernel ended the server in its cgroup in
  all three runs. B holds 6,640 rooms (13,284 connections, 520 MB RSS
  open and 591 MB after the close).
- B trips at 7,304 rooms (14,608 connections). The first run was valid.
  When its connections closed, RSS rose to 665 MB, below the memory
  rule's 699 MB and the cgroup's 720 MB, but the host stalled and needed
  a reboot. The kernel ended no process. So on a t4g.micro, the memory
  rule's limit is too high for the host itself.

#### Windows 24 to 26: task state, watch channels and TLS buffers

Five more PRs cut what an idle connection holds:

- #2092 boxes the large, brief awaits of a connection's tasks.
- #2093 ends the upgrade task early and trims task and queue state.
- #2095 replaces two tokio watch channels and trims queue rows.
- #2096 frees a closing socket before its room cleanup waits.
- #2094 holds no TLS buffer while a connection waits.

Each window had its own hosts, and all three ran at the same time. Window
24 compared #2092 with `main`, and window 25 compared #2094 with `main`.
Window 26 compared #2093, #2095 and #2096 together with #2092. GP2 ran in
a 640 MB memory cgroup.

| Host | Cell | Window 24 | Window 25 | Window 26 |
| --- | --- | --- | --- | --- |
| t4g.micro | GP2 | 6,640 to 8,034 | 6,640 to 6,640 | 8,034 to 10,692 or more |
| t4g.micro | G2 (corpus, `zstd_stream`) | 968 to 1,064 | 968 to 1,064 | 1,287 to 1,170 |
| t4g.micro | GI | 470 to 428 | 517 to 470 | 568 to 568 |
| c7g.xlarge | G2 | 3,520 to 3,520 | 3,200 to 3,200 | 3,520 to 3,520 |
| c7g.xlarge | GI | 1,430 to 1,430 | 1,430 to 1,430 | 1,430 to 1,573 |

| Window | RSS per connection, 13,280 open | Highest RSS of the run |
| --- | --- | --- |
| 24 (#2092) | 39.2 to 28.0 KiB | 44.5 to 33.4 KiB |
| 25 (#2094) | 39.2 to 35.3 KiB | 44.7 to 40.4 KiB |
| 26 (#2093, #2095, #2096) | 28.0 to 19.9 KiB | 33.3 to 20.3 KiB |

- By the rule as written, windows 24 and 25 did not accept their change,
  because B was one step lower in GI. Window 26 then decided nothing.
- The owner accepted all five PRs: the memory gain is large, and CPU per
  delivered frame is equal or almost equal (GI in window 25: 7.0 and
  7.1 µs).
- An A/A check after the windows ran the same binary in both arms. G2
  differed by one or two steps on two of three hosts. This is why a
  difference in one cell now needs a second window.
- Amazon Linux's `update-motd` timer ran `dnf` during one measured run on
  each t4g.micro. Later windows mask it.
- `tests/idle_connection_footprint.rs` now guards this gain. At v0.17.0,
  over plain TCP, an idle connection kept 4 tasks and about 11 to 12 KB of
  heap. In v0.16.3 it kept 5 tasks and 77 KB. The #636 obligation below
  later removed the separate Ping task and halved the read buffer to 3
  tasks and about 10.6 KB. With the `tls` feature, the same test also guards
  an idle TLS connection at 3 tasks and at most 15 KiB of heap.

#### Not done: the ping schedule and the write buffer

A local heap profile of `main` at `92dee018` has about 15.4 KB per idle
TLS connection.

- **Ping schedule.** The Ping task and its timer hold about 0.5 KB of
  that (3%). Moving the schedule into the writer was deferred here and
  later completed with the read-buffer reduction under #636 (below).
- **Write buffer.** It holds about 0.8 KB (5%) per idle connection, and
  tungstenite has no call to shrink it.
- Reopen when a profile puts one of them at 10% or more of the memory per
  connection, or when tungstenite can release its write buffer.

### #2020 writer per-frame work

PR #2090 removed work that the writer did for each frame:

- It polled each write once before it armed the write's deadline timer,
  while the clock was still before the deadline.
- It borrowed the server metrics instead of cloning their shared `Arc`.
- It read a flag instead of taking the queue lock to learn whether an
  unsupported-format report was pending.

Window 23 swept `main` (arm A) against the PR head (arm B) by the #2014
code-change rule, in the slice's cells. G32 is the corpus cell with
`zstd_stream`. G64 and G128 use 256 B padding at 10 Hz with a shared tick,
in v3-compact without a codec, because `zstd_stream` state for 64 to 128
players exceeds the generators' memory. Both arms set `irq` on the
t4g.micro.

| Host | Cell | A | B |
| --- | --- | --- | --- |
| t4g.micro | G32 (corpus, `zstd_stream`) | 22 | 20 (−9%) |
| t4g.micro | G64 | 9 | 9 |
| t4g.micro | G128 | 2 | 2 |
| c7g.xlarge | G32 (corpus, `zstd_stream`) | 66 | 72 (+9%) |
| c7g.xlarge | G64 | 24 | 26 (+8%) |
| c7g.xlarge | G128 | 5 | 5 |

- The change is not accepted: B is lower in the t4g.micro G32 cell. At 22
  rooms A passed 3 of 3 runs and B 1 of 3. At 20 rooms B's p99 was 1 to
  3 ms higher than A's in each pair of runs. The cause is not measured.
  PR #2090 closed without a merge.
- Development checks before the window gave B 3.0% to 6.3% less CPU per
  delivered frame on the c7g.xlarge, with every B run below every A run,
  and no clear change on the t4g.micro.
- Network games on the t4g.micro: 10 G32 rooms (about 745 kB per room-second
  out), and no G64 or G128 room, because one room needs more than 64 Mbit/s
  out. Without per-tick batching (#2050), the t4g.micro's G32 cell is
  network-bound below its CPU limit.
- All 93 runs are valid, every decoded receipt matched its send's digest,
  and no run is void.
- A profile of the t4g.micro G32 cell with the `irq` setting puts network
  per-packet work at 15% of server samples, against 25% in window 19
  without it. The producer's enqueue for each recipient is 7.7%: the
  global attempted counter, which it increments under the queue lock, is
  2.7%, and the queue lock is 1.5%.
- Window 27 repeated window 23 on new hosts with the same binaries. Both
  arms held the same count in every cell: 22, 9 and 2 rooms on the
  t4g.micro, and 66, 24 and 5 on the c7g.xlarge. So none of window 23's
  differences repeats, and the change has no measured gain or cost. It
  stays not accepted.

### #2021 room-per-core comparison (development)

Development check only, on the window 23 hosts with `main`. It compared
one server process (A) with one server process per vCPU (B). Each B
process was pinned to its own CPU, had one tokio worker and its own port,
and served an equal share of the rooms through its own runner. B's
processes share no user-space state, so B shows what removing that
sharing gives. It is not a strict upper bound for a design in one
process: separate processes also have costs that one process does not
have, such as a runtime and a listener each.

- t4g.micro G2: no gain. Server CPU was within 1% at 1,064 to 1,288
  rooms, and B held no more rooms than A.
- t4g.micro G32: 6% to 13% less server CPU at 18 to 22 rooms. Both arms
  held 22 rooms, the highest count tested, so the check did not find
  B's limit.
- c7g.xlarge G32 at 64 rooms: 17% less server CPU, and p99 32 to 33 ms
  against 42 to 44 ms.
- So on the t4g.micro this check gives no sign that room-per-core can
  reach the #2021 experiment threshold (15% more games in a t4g.micro
  cell) in G2. In G32 the CPU saving is smaller than that threshold, but
  the check did not measure B's room limit. #2021 has the proposal to
  park it for the t4g.micro and to reopen it for hosts with 4 or more
  vCPUs.
- That proposal used the 15% threshold, which no longer applies to
  feature-gated experiments (see [Measure](#measure)).

### #2021 room-per-core stand-in (windows 31 and 32)

The owner chose to measure before any new code. Both arms ran the released
v0.17.0 binary. Arm A is one process with the default runtime. Arm B is one
process per CPU, each pinned to its CPU, with one tokio worker, its own port
and an equal share of the rooms. A B run is judged by the p99 of all its
latencies together. Steps were at most 5%, and window 32 repeated window 31
on new hosts.

| Host | Cell | Window 31: A / B | Window 32: A / B |
| --- | --- | --- | --- |
| t4g.micro | G2 | 1,287 / 1,113 (-14%) | 1,287 / 1,287 (0%) |
| t4g.micro | G8 | 132 / 138 (+5%) | 151 / 165 (+9%) |
| t4g.micro | G32 | 24 / 27 (+12%) | 27 / 26 (-4%) |
| c7g.xlarge | G2 | 3,688 / 4,065 (+10%) | 4,065 / 4,268 (+5%) |
| c7g.xlarge | G8 | 435 / 456 (+5%) | 478 / 526 (+10%) |
| c7g.xlarge | G32 | 69 / 78 (+13%) | 75 / 89 (+19%) |

- **Decision.** B is higher in G8 on the t4g.micro in both windows, and no
  cell is lower in both. So by the registered rule, a design note follows.
  This does not accept room-per-core.
- **Value on the t4g.micro.** The network (64 Mbit/s each way) sets the
  sustained G8 games there: 103 to 108 rooms in both arms. So the G8 gain
  does not raise them. In G2, which the CPU limits, B has no gain.
- **CPU per delivered frame on the c7g.xlarge** (window 32): B uses 8% less
  in G2, 7% less in G8 and 17% less in G32.
- **Tail latency.** B cannot move work to an idle CPU. Two of its three runs
  at 27 G32 rooms on the t4g.micro in window 32 had a p99 of 883 and
  2,519 ms.
- All 240 runs are valid, and none is void. In window 31, B's G32 count on
  the t4g.micro depends on the combined p99: by its worst process alone, B
  would trip at 24 rooms.

### #2021 room-per-core prototype (windows 33 and 34)

The prototype is one server process with one current-thread runtime per CPU.
Each runtime is on its own pinned thread and has its own port, so all players
of a room are on one core. It does not merge. Arm A is the default runtime,
from the same source. Both arms have a PGO profile, each trained in its own
mode. Steps were at most 5%, and window 34 repeated window 33 on new hosts.
Arm D is a follow-on on the window 34 hosts, with one sweep for each cell:
the same runtimes on one shared port. There the kernel spreads the
connections, no connection moves, and most rooms span cores.

| Host | Cell | Window 33: A / B | Window 34: A / B | D |
| --- | --- | --- | --- | --- |
| t4g.micro | G2 | 1,287 / 1,488 (+16%) | 1,351 / 1,418 (+5%) | 1,073 |
| t4g.micro | G8 | 158 / 208 (+32%) | 158 / 228 (+44%) | 189 |
| t4g.micro | G32 | 24 / 30 (+25%) | 24 / 35 (+46%) | 27 |
| c7g.xlarge | G2 | 4,065 / 4,268 (+5%) | 4,065 / 4,268 (+5%) | 4,116 |
| c7g.xlarge | G8 | 478 / 736 (+54%) | 478 / 736 (+54%) | 687 |
| c7g.xlarge | G32 | 78 / 111 (+42%) | 78 / 111 (+42%) | 75 |

- **Decision.** B is higher in every cell in both windows. By the registered
  rule, the feature follows. It gets its own two windows.
- **Sustained games on the t4g.micro** (window 34, the network included): G2
  1,351 to 1,418, G8 104 to 131, G32 10 to 11.
- **Why B gains more than one process per CPU did** (windows 31 and 32). A
  worker of the multi-thread runtime has a queue for 256 tasks. Under load
  it overflows, and the newer half waits in a global queue. Writers then run
  before their room's other senders, and each write carries fewer messages.
  The current-thread scheduler has no such limit. In t4g.micro G8, B sends
  33% fewer packets and 19% fewer bytes for each message.
- **Why rooms must stay on one core.** D uses about as much CPU per message
  as B in G8 (7.7 us and 7.8 us on the t4g.micro, A 10.4 us), but its tail
  latency is worse. It is lower than A in t4g.micro G2, and it has no gain
  in c7g.xlarge G32.
- **Limit.** A full core cannot give work to another core. In one B run in
  t4g.micro G32 at 35 rooms, the core with 18 rooms fell seconds behind,
  and the core with 17 did not. That run is invalid, because messages were
  still on their way when it ended. The server dropped none.
- The windows have 195 and 216 runs, and D has 72. Three are invalid: the run
  above, and two with `generator_saturated` (arm A at 81 rooms and D at 90
  rooms, both in c7g.xlarge G32). None is void.

### #2124 global queue first (window 35)

This change sets `global_queue_interval(1)` on today's multi-thread runtime,
so a worker takes the tasks that overflowed before its own. It has a part of
the prototype's gain without a new design. Only the t4g.micro ran.

| Cell | A: games (sustained) | B: games (sustained) |
| --- | --- | --- |
| G2 | 1,287 (1,287) | 1,226 (1,226) |
| G8 | 158 (105) | 173 (132) |
| G32 | 25 (10) | 25 (11) |
| GP2 | 14,230 (14,230) | 14,230 (14,230) |

- **Decision: not accepted.** G2 is lower. The worker now always runs the
  newer half of its tasks first, so the older half waits longer. In G2 a
  write has only one message, so nothing makes up for the longer wait.
- Local runs near the limit show the same loss in G2, and intervals of 2 and
  3 also have a worse G2 tail than today's runtime.
- #2124 is closed, because #2021 is accepted. A room's tasks wake each other
  on one core thread, and that thread's local queue has no size limit, so none
  of them overflows. Only wakes from other threads use a second queue.

### #2021 core runtimes, a core for every room (windows 36 and 37)

`server.core_runtimes` turns the prototype into a server feature: one
current-thread runtime per CPU behind one port. A connection moves to its
room's core when it joins. Arm A is the same commit without the feature.
Both arms have a PGO profile, each trained in its own mode. Steps were at
most 5%, and window 37 repeated window 36 on new hosts. GM mixes rooms of
2, 8 and 32 players and counts points: 1,000 points are 429 G2, 53 G8 and
8 G32 rooms.

| Host | Cell | Window 36: A / B | Window 37: A / B |
| --- | --- | --- | --- |
| t4g.micro | G2 | 1,287 / 1,168 (-9%) | 1,351 / 1,113 (-18%) |
| t4g.micro | G8 | 158 / 173 (+9%) | 151 / 208 (+38%) |
| t4g.micro | G32 | 26 / 30 (+15%) | 26 / 28 (+8%) |
| t4g.micro | GM | 1,093 / 1,041 (-5%) | 1,041 / 900 (-14%) |
| t4g.micro | GP2 | 14,230 / 14,230 (0%) | 14,230 / 14,230 (0%) |
| t4g.micro | GIS | 3,473 / 3,308 (-5%) | 3,308 / 3,473 (+5%) |
| c7g.xlarge | G2 | 3,872 / 4,065 (+5%) | 3,872 / 4,065 (+5%) |
| c7g.xlarge | G8 | 456 / 668 (+46%) | 456 / 668 (+46%) |
| c7g.xlarge | G32 | 72 / 78 (+8%) | 72 / 78 (+8%) |
| c7g.xlarge | GM | 3,197 / 3,883 (+21%) | 2,900 / 3,883 (+34%) |

- **Decision: not accepted in this form.** G2 and GM on the t4g.micro are
  lower in both windows.
- **Sustained games on the t4g.micro** (the network included, both
  windows): G8 104 to 137, G32 10 to 11.
- **Why B loses there.** For 1 to 4 seconds, one CPU of the t4g.micro can
  run slower. A room on that core cannot use the other CPU, which still has
  time left. The slowdown comes from outside the server: arm A shows it too,
  but its two workers share the work.
- **Room size decides.** On the t4g.micro, one core per room saves almost no
  CPU time per message with two players, 14% with four and 20% with eight.
- **Next form.** The shared runtime accepts and serves every connection, and
  a room gets a core when it has three connections.
- The windows have 258 and 249 registered runs. One is invalid: B in GM on
  the c7g.xlarge at 4,077 points, with all four cores full. None is void.

### #2021 core runtimes, a core for larger rooms (windows 38 to 40)

**Decision: accepted.** This is the form that `main` has. Arm B runs a room on one core when it has
at least `server.core_runtimes_min_connections` connections. Arm A is the
same commit without the feature.

- **Window 38 decides nothing.** It gave B a limit of 3 on both hosts, and
  it was stopped after 42 runs, when B had lost one step in c7g.xlarge G2
  (3,688 against 3,872). The registration did not allow for that stop.
- **The limit became a setting.** In exploratory runs at 3,872 rooms on that
  host, B passed 0 of 15 runs with a limit of 3, 8 of 8 with a limit of 2,
  and A passed 8 of 14. The c7g.xlarge does not share its CPUs with other
  machines.
- **Windows 39 and 40** ran to their ends with a limit of 3 on the t4g.micro
  and 2 on the c7g.xlarge. Window 40 repeated window 39 on new hosts, with
  the same binaries.

| Host | Cell | Window 39: A / B | Window 40: A / B |
| --- | --- | --- | --- |
| t4g.micro | G2 | 1,351 / 1,226 (-9%) | 1,287 / 1,287 (0%) |
| t4g.micro | G8 | 165 / 208 (+26%) | 158 / 190 (+20%) |
| t4g.micro | G32 | 26 / 31 (+19%) | 25 / 28 (+12%) |
| t4g.micro | GM | 900 / 1,204 (+34%) | 1,041 / 1,204 (+16%) |
| t4g.micro | GP2 | 14,230 / 14,230 (0%) | 14,230 / 14,230 (0%) |
| t4g.micro | GIS | 3,308 / 3,473 (+5%) | 3,473 / 3,473 (0%) |
| c7g.xlarge | G2 | 3,872 / 4,065 (+5%) | 3,872 / 4,065 (+5%) |
| c7g.xlarge | G8 | 435 / 637 (+46%) | 456 / 701 (+54%) |
| c7g.xlarge | G32 | 72 / 78 (+8%) | 75 / 78 (+4%) |
| c7g.xlarge | GM | 3,045 / 3,883 (+28%) | 3,045 / 4,077 (+34%) |

- **Why accepted.** The registered rule asks that B is higher in the same
  t4g.micro cell in both windows, and that no cell on either host is lower
  in both. G8, G32 and GM are higher in both, and none is lower in both.
- **Release builds have the feature, and the setting is off by default.**
  After window 40, a build with the feature and the setting off ran against
  A on the t4g.micro: 1,351 against 1,226 rooms in G2, 158 against 151 in
  G8, and 14,230 in both for GP2. Its CPU time per message was within about
  1% of A, so the higher counts are noise.
- **Sustained games on the t4g.micro** (the network included, both
  windows): G8 104 to 134 and 105 to 137, G32 10 to 11.
- **Rooms of two on the t4g.micro.** They stay on the shared runtime there,
  so B cannot gain. Its CPU time per message at 1,351 rooms was 11% higher
  in window 39 and 3% higher in window 40. A local test found the cause of
  about 2%: a task that can move keeps its state in a separate allocation.
- **CPU time per message elsewhere** (window 39 / 40): 24% / 25% less in
  t4g.micro G8, 22% / 23% less in t4g.micro G32, 25% / 28% less in
  c7g.xlarge G8 and 19% / 20% less in c7g.xlarge G32.
- **Memory on the t4g.micro.** The server process of B needs 2% to 3% more
  in GP2, and 12% to 13% more in GIS.
- Window 39 has 267 runs. Three are invalid, all of them B one step above
  its count: two with `generator_saturated` in c7g.xlarge G32, and one in
  GIS in which the server ran out of memory. Window 40 has 258 runs. One is
  invalid: B in GIS one step above its count, in which the host ran out of
  memory. No run is void.

### v0.17.0 re-baseline (windows 28 and 29)

Windows 28 and 29 compared the released v0.16.3 (A) and v0.17.0 (B)
binaries, both with their PGO profiles. They decide no change. v0.17.0
has the #2019 memory changes.

| Cell | t4g.micro A | t4g.micro B | c7g.xlarge A | c7g.xlarge B |
| --- | --- | --- | --- | --- |
| G2 (corpus, `zstd_stream`) | 1,170 | 1,287 (+10%) | 3,520 | 3,872 (+10%) |
| G32 (corpus, `zstd_stream`) | 22 | 24 (+9%) | 72 | 72 |
| G64 | 9 | 10 (+11%) | 24 | 26 (+8%) |
| G128 | 2 | 2 | 5 | 5 |
| GI | 517 | 568 (+10%) | 1,573 | 1,730 (+10%) |
| GIS | 1,102 | 2,594 (+135%) | 7,938 | 10,564 (+33%) |
| GP2 | 3,410 | 14,230 (+317%) | not run | not run |

- **What ends each sweep.** GP2 ends when the kernel kills the server at
  its 640 MB memory cgroup limit. GIS ends on the memory rule in A and on
  p99 in B. Every other cell ends on p99.
- **Memory per GP2 connection** (RSS plus socket memory, at the highest
  count that each arm held): 86 KiB in A and 18 KiB in B.
- **CPU per delivered G2 frame** at B's count: 34.8 and 30.0 µs on the
  t4g.micro, and 23.7 and 21.3 µs on the c7g.xlarge.
- **Sustained games on the t4g.micro** (64 Mbit/s each way) are 1,287 in
  G2, 536 in GI, 532 in GIS, 10 in G32, and 0 in G64 and G128 for B. So
  the network, and not the server, now limits GIS on this host.
- **GI against GIS.** A GI room costs little on average, but all GI rooms
  send within the same 100 ms. Spreading them holds 4.6 times as many
  rooms in B on the t4g.micro and 6.1 times as many on the c7g.xlarge.
- **Window 29** repeated GIS on both hosts and GP2, because the runner's
  payload budget, not the server, had ended those window 28 sweeps. The
  table has window 29's counts for them.
- Most gains are one sweep step in one window. GP2 and GIS are far above
  the noise.

Windows 28 and 29 did not run G4, G8 and G16. Windows 31 and 32 give these
v0.17.0 counts, with captured browser play and `zstd_stream`:

| Cell | t4g.micro | Sustained on the t4g.micro | c7g.xlarge | Source |
| --- | --- | --- | --- | --- |
| G4 | 394 | 330 | 1,102 | One-arm sweep after window 31 |
| G8 | 132 and 151 | 104 and 105 | 435 and 478 | Arm A of windows 31 and 32 |
| G16 | 68 | 35 | 189 | One-arm sweep after window 31 |

The one-arm sweeps used 5% steps with three runs for each count, from a
start count that single probe runs in 20% steps found. All their runs are
valid, and none is void.

### #2023 kernel TLS (experiment)

PR #2103 added kernel TLS behind a Cargo feature. After the rustls
handshake, a TLS 1.3 connection gave its record layer to the Linux kernel,
which then encrypted and decrypted inside the socket calls.

Window 30 compared one `main` commit without the feature (A) and with it
(B), both without PGO, in steps of at most 5%. B handed every connection
to the kernel. For GP2, the memory rule also counted the growth of
unreclaimable kernel slab, because kernel TLS keeps its state there.

| Host | Cell | A | B |
| --- | --- | --- | --- |
| t4g.micro | G2 (corpus, `zstd_stream`) | 1,168 | 1,168 |
| t4g.micro | G8 (corpus, `zstd_stream`) | 151 | 132 (−13%) |
| t4g.micro | G32 (corpus, `zstd_stream`) | 24 | 22 (−8%) |
| t4g.micro | GP2 | 14,230 | 14,230 |
| c7g.xlarge | G2 | 3,688 | 3,346 (−9%) |
| c7g.xlarge | G8 | 435 | 396 (−9%) |
| c7g.xlarge | G32 | 69 | 66 (−4%) |

- The experiment is not accepted: B is higher in no cell. That alone
  decides it, so no second window ran. The lower cells come from one
  window. No release contained the feature, and PR #2114 removed it.
- CPU per delivered frame on the t4g.micro is 6% to 7% higher in B. User
  time falls, but kernel time rises by more. Bytes on the wire are equal
  within about 2%.
- At 14,230 GP2 rooms, B's server holds 3.0 KiB less per connection and
  the kernel holds 3.8 KiB more, so B needs about 0.8 KiB more in total.
- Reopen only with evidence that the kernel's TLS path costs less CPU per
  small record than rustls does on these hosts.

### #2024 default limits

The default limits now come from these measurements (#2134):
`security.max_connections` is 20,000, `server.max_rooms_per_game` is 5,000,
and `protocol.max_players_limit` is 128. The
[deployment guide](../deployment.md#measured-capacity) has the measured
capacity and says when to change them.

### #2022 io_uring (parked)

A design note on the issue compared the options before any code. The owner
parked the slice on 2026-12-22.

- io_uring can save at most the syscall share of server CPU: in window 19,
  2.5% (G32) to 6.0% (G2) on the t4g.micro. The TCP stack and the
  per-packet network work stay.
- tokio has no io_uring sockets. The other runtimes need each connection
  to move to them after the upgrade. A ring thread beside tokio adds two
  handoffs between threads to each read and write.
- Reopen when tokio supports io_uring for TCP sockets in its own runtime,
  or when a t4g.micro profile puts the syscall share at 10% or more.

### #636 near-idle connection memory

The first finite #636 obligation measured and reduced the memory of a
near-idle connection. Each connection now keeps its Ping schedule and probe
state in one small box owned by the socket writer; the separate Ping task
and its one-slot mailbox are gone. The WebSocket read buffer starts at 512 B
instead of 1 KiB. In the captured browser play of #2014, 93% of client
frames are under 400 B, so the smaller buffer still holds every small frame.

Measurement: Linux aarch64, Rust 1.94.0, system allocator, server built with
`--features tls` (lean TLS buffers). A heaptrack live-heap run compared the
server with 64 authenticated TLS connections in 32 two-player rooms against
the same server with zero connections. Three runs per arm:

| Arm | Runs (bytes per connection) | Median |
| --- | --- | --- |
| Base `e4b05c56` | 16,507.9; 16,520.1; 16,717.7 | 16,520.1 |
| Candidate | 15,543.1; 15,533.5; 15,575.4 | 15,543.1 |

The median fell by 977.0 bytes per connection (5.91%). The plain-TCP
`idle_connection_footprint` test measured 11,683 bytes per connection and 4
tasks on the base build; after this change it measures about 10.6 KiB and 3
tasks. The existing capacity,
allocation, Callgrind, and exact-delivery gates are unchanged. This is a
local heap result, not a new t4g.micro capacity sweep.

The second finite #636 obligation removed the inline map-slot cost of the
client and session records. `ConnectionManager::clients` and
`SessionRecords.active` now store `Box` values, so each shard table holds
one pointer per entry instead of the full inline record. The tracked
plain-TCP `idle_connection_footprint` test runs 16 warmup and 64 measured
authenticated connections in 32 two-player rooms on Linux aarch64, Rust
1.94.0, with the system allocator. Five runs per arm:

| Arm | Runs (bytes per connection) | Median |
| --- | --- | ---: |
| Base `453aa8d6` | 10,920; 10,668; 10,633; 10,794; 10,760 | 10,760 |
| Candidate | 9,944; 9,968; 9,949; 9,954; 9,947 | 9,949 |

The median fell by 811 bytes per connection (7.54%), and every candidate run
is below every base run. The same test with `--features core-runtimes`
measures 9,674 bytes per connection on the candidate. No wire, API, or
observable behavior changed. This is a local heap result, not a new
t4g.micro capacity sweep.

The third finite #636 obligation made rare outbound queue state lazy. The
production `SharedQueue` fell from 784 to 448 bytes. Unsupported-format gaps
and notice throttles allocate on first use; delivery counters and the flushed
frontier share one lazy box; capacity-release timestamps allocate only after a
lane fills; the first member index stays inline; and the duplicate capacity
fields are gone. The same tracked plain-TCP test ran five fresh default runs
per arm:

| Arm | Runs (bytes per connection) | Median |
| --- | --- | ---: |
| Base `1d642fd2` | 9,947; 9,963; 9,956; 9,963; 9,979 | 9,963 |
| Candidate | 9,564; 9,551; 9,560; 9,548; 9,552 | 9,552 |

The median fell by 411 bytes per connection (4.13%), and every candidate run
is below every base run. With `--features core-runtimes`, the candidate
measured 9,595 to 9,597 bytes per connection on the default runtime and 9,265
to 9,269 on room cores. The plain-TCP ceiling fell from 11 KiB to 10 KiB on
Linux and Windows; macOS keeps an 11 KiB ceiling because its native
synchronization state adds per-connection heap (10,269 bytes measured in the
2026-12-31 scheduled run on `2fcaf063`). The
`shared_queue_state_stays_small` unit test caps the test-build `SharedQueue`
at 552 bytes on Linux and Windows and 608 bytes on macOS, where seven embedded
`std::sync::Mutex` values are 8 bytes larger; the candidate measures 528 bytes
on Linux (536 with all features) and the macOS all-feature run measured 592
bytes. No wire, API, or observable behavior changed. This is a local heap
result, not a new t4g.micro capacity sweep.

The next finite #636 obligation compacted per-connection state and map values.
`InMemoryDatabase.rooms` and `ReconnectionManager.pre_issued` store boxed
values, and pre-issued credentials keep only the fields used at disconnect.
`ClientConnection` stores lazy codec state, a boxed reconnect identity, and a
shared-budget error-reply gate; the close channel stores a boxed request and
the active Ping probe is boxed. The connection record fell from 528 to 472
bytes; `ConnectionCodecs` fell from 64 to 32; `ErrorReplyGate` fell from 48 to
32; `PingProbeState` fell from 72 to 32; and `PreIssuedCredential` fell from
104 to 72. The same tracked plain-TCP test ran five fresh default runs per arm
on Linux aarch64, Rust 1.94.0, with the system allocator:

| Arm | Runs (bytes per connection) | Median |
| --- | --- | ---: |
| Base `b5e0e8d8` | 9,538; 9,577; 9,550; 9,568; 9,556 | 9,556 |
| Candidate | 9,264; 9,255; 9,257; 9,267; 9,272 | 9,264 |

The median fell by 292 bytes per connection (3.06%), and every candidate run
is below every base run. With `--features core-runtimes`, the candidate
measured 9,285; 9,301; 9,324 bytes per connection on the default runtime and
9,036; 9,021; 9,009 on room cores. All four `--all-features` footprint tests
passed: plain 9,580, core runtime 9,236, close guard 9,140, and TLS
13,160; 13,161; 13,180 bytes per connection. The unit guards cap
`ClientConnection` at 480 bytes (488 on macOS, where its embedded
`std::sync::Mutex` is 8 bytes larger), `ConnectionCodecs` at 32,
`ErrorReplyGate` at 32, `PingProbeState` at 32, and `PreIssuedCredential` at
72. Test-only
connection manager helpers moved to the repository-only test module, and the
clean published archive is 748,593 bytes under the 749,000-byte ceiling. No
wire, API, or observable behavior changed. This is a local heap result, not a
new t4g.micro capacity sweep.

The fifth finite #636 obligation compacted resolved application contexts,
connection identity reads, and map shard tables. Open-policy connections keep
only their deterministic application UUID and materialize the fixed context
when a caller needs it; allowlist connections share the configured snapshot's
allocation; `ClientConnection` fell from 472 to 384 bytes (392 with all
features). Socket tasks now read the connection's existing lifecycle player
identity instead of a second `Arc<RwLock<PlayerId>>`, and the RelayStats
handshake flag allocates only when that opt-in ticker is enabled. The
connection- and room-scoped bookkeeping maps now use 16 shards instead of the
CPU-count default, which had allocated one minimum table per populated shard;
the test footprint no longer varies with host CPU count. The tracked
plain-TCP test ran five fresh runs per arm on Linux aarch64, Rust 1.94.0,
with the system allocator:

| Arm | Runs (bytes per connection) | Median |
| --- | --- | ---: |
| Base `756aa04f` | 9,274; 9,255; 9,273; 9,271; 9,263 | 9,271 |
| Candidate | 8,941; 8,951; 8,954; 8,945; 8,947 | 8,947 |

The median fell by 324 bytes per connection (3.50%), and every candidate run
is below every base run. All four `--all-features` footprint tests passed:
plain 9,271, core runtime 8,940, close guard 8,819, and TLS
12,841; 12,860; 12,854 bytes per connection. The plain-TCP ceiling fell from
10 KiB to 9,728 bytes on Linux and Windows and from 11 KiB to 10,752 bytes on
macOS. The `ClientConnection` size guard fell from 480 to 392 bytes plus the
platform mutex delta. Test-only connection injectors and task-size hooks moved
to the repository-only test module, so the clean published archive is 748,782
bytes under the 749,000-byte ceiling. No wire, API, or observable behavior
changed. This is a local heap result, not a new t4g.micro capacity sweep.

The sixth finite #636 obligation compacted the remaining near-idle connection
state. The receive task stores the request UUID instead of a formatted string,
derives its configuration timeouts on demand, reads the lifecycle player id
directly, and records only an armed flag for its inbound timer, so its task cell
fell from 768 to 640 bytes. Pre-issued reconnect credentials store a UUID
instead of a token string (64 bytes, down from 72), and the transport-report
mutex allocates only when first used (`ClientLifecycle` fell from 128 to 104
bytes). Database
test-only hooks moved to the repository-only test module, so the clean archive
is 747,962 bytes under the 749,000-byte ceiling. No wire, API, or observable
behavior changed.

The tracked plain-TCP test ran five fresh runs per arm on Linux aarch64, Rust
1.94.0, with the system allocator:

| Arm | Runs (bytes per connection) | Median |
| --- | --- | ---: |
| Base `2a7ea69f` | 8,939; 8,927; 8,947; 8,943; 8,950 | 8,943 |
| Candidate | 8,712; 8,718; 8,708; 8,716; 8,721 | 8,716 |

The median fell by 227 bytes per connection (2.54%), and every candidate run
is below every base run. All four `--all-features` footprint tests passed:
plain 8,918, core runtime 8,628, close guard 8,484, and TLS
12,481; 12,494; 12,493 bytes per connection. The plain-TCP ceiling fell from
9,728 to 9,216 bytes on Linux and Windows and from 10,752 to 10,496 bytes on
macOS. This is a local heap result, not a new t4g.micro capacity sweep.

The same test also guards idle TLS connections when the `tls` feature is
enabled. The TLS trial opens 16 warmup connections (8 two-player rooms) and 64
measured connections (32 two-player rooms) through the production TLS
acceptor. A helper copy of the test binary drives blocking rustls clients in
another process, so client TLS state stays outside the measured server heap.
The trial asserts 3 tasks per connection and a 15 KiB per-connection heap
ceiling. The trial makes three fresh server measurements in one process and
requires every run to stay under the ceiling.

Command: `cargo nextest run --profile ci --cargo-profile ci --locked
--all-features --test idle_connection_footprint --no-capture`. On Linux
aarch64, Rust 1.94.0, system allocator, three runs measured 13,868; 13,864;
13,862 bytes per connection (median 13,864) with 192 tasks. With
`--features tls`, three runs measured 13,521; 13,503; 13,549 bytes (median
13,521). Affinity runs on 1 to 12 CPUs measured 13,386 to 13,552 bytes with
`--features tls` and 13,710 to 13,868 bytes with all features.

Negative controls: the pre-#2219 source fails the TLS trial's task assertion
with 256 tasks for 64 connections (one extra Ping task per connection) and
15,318 bytes per connection. Disabling lean TLS buffers on the current source
holds 19,495 bytes per connection and fails the 15 KiB ceiling.

### #636 close-time and reconnection-record guards

`tests/idle_connection_footprint.rs` also guards mass close while
`allocation-tracking` is enabled. The trial keeps 16 warmup connections open,
opens 64 measured two-player connections, sends each an 8 KiB invalid text
frame to grow its read buffer, and closes all 64 at once. A dev-only gate holds
every unregister before room cleanup. The trial drops the client objects first
and requires at most 4 tasks and 12 KiB of live heap per closed connection,
measured from the 16-connection baseline.

Command: `cargo nextest run --profile ci --cargo-profile ci --locked
--all-features --test idle_connection_footprint --no-capture`. On Linux
aarch64, Rust 1.94.0, system allocator, the trial measured 9,856 bytes and 256
tasks (4 tasks per connection) for 64 closed connections. Negative control:
restoring the borrowed receive drain, which keeps the 8 KiB read buffer alive
while cleanup waits, measured 20,528 bytes per connection and failed the 12 KiB
ceiling.

`tests/reconnection_expiry_allocations.rs` guards the reconnect-record table.
The trial registers 4,096 disconnected players across 64 rooms and requires at
most 768 bytes per record at 64, 512, and 4,096 records. It discards every
record and registers the same players again, requiring no table growth. The
boxed table measured 666, 510, and 490 bytes per record and reused the exact
2,010,384-byte live table on the second cycle. Negative control: storing inline
records measured 1,042 bytes per record at 64 records and 866 at 4,096 and
failed the ceiling.

Command: `cargo nextest run --profile ci --cargo-profile ci --locked
--all-features --test reconnection_expiry_allocations --no-capture`.
