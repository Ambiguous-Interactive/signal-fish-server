# Games per server

Issue [#2014](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/2014)
asks how many concurrent games one server process can hold, and how to
raise that number. This record keeps the method, results, and decision of
each slice. Line references are at `0b5beae7`.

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
feature-gated experiments.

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

In GI, a run also trips when server RSS plus kernel socket memory exceeds
75% of host memory, or when the server refuses a connection.

## Runner settings

Slice #2015 extends the capacity runner for this campaign. One cell is these
`CAPACITY_RUNNER_*` variables (see `RunConfig::from_env` in
`tests/capacity_runner/config.rs`):

- `ROOMS`, `PLAYERS`, `RATE_PER_SENDER`, `PAYLOAD_BYTES=256`,
  `PAYLOAD_SHAPE` (`float-heavy` for G4, else `padding`),
  `SEND_ALIGNMENT=tick-aligned`, `ENCODING=v3-json`, `CLASS=reliable`.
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
