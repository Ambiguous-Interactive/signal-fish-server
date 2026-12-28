# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- The published crate no longer includes ten more inline test modules, which makes the crate download smaller (#2000).
- The published crate no longer includes the next ten large inline test modules, which makes the crate download smaller (#2000).
- The Ping schedule now shares the writer and the WebSocket read buffer starts at 512 B, which uses less idle memory (#636). Stalled writes still close at the Pong timeout.

### Fixed

- Dashboard history now records configured `active_connections` and `rooms_created` fields in `/metrics`; before, it ignored them and could fall back to `active_rooms` (#2220).

## [0.18.0] - 2026-12-27

### Added

- The new `server.core_runtimes` setting (`false` by default) starts one more thread for each CPU, and runs each room with at least `server.core_runtimes_min_connections`
  connections (`3` by default) in one of them. In tests it gave 20% to 54% more 8-player rooms; it needs a Unix system and the new `core-runtimes` Cargo feature, which release
  builds have (#2021).

### Changed

- **Breaking:** Three default limits now come from measured capacity: `security.max_connections` is 20,000 (was 10,000), `server.max_rooms_per_game` is 5,000 (was 1,000), and
  `protocol.max_players_limit` is 128 (was 100). A config that keeps the default player limit now fails startup when 128 times `security.max_connection_info_bytes` is more
  than `security.max_outbound_message_size` (#2024).
- The deployment guide has measured room counts for v0.17.0 on two AWS hosts, and its memory figures now match v0.17.0: about 18 KiB per near-idle connection, and a
  `security.max_connections` of about 20,000 on a t4g.micro instead of 12,000. It also tells operators to set the open-file limit above `security.max_connections` (#2024).
- The published crate no longer includes standalone test source files, which makes the crate download smaller (#2194).
- The published crate no longer includes six of the largest inline test modules, which makes the crate download smaller (#2000).

### Fixed

- MessagePack game data with extra bytes after its first value is no longer converted to JSON. The server refuses the conversion with an `unsupported_format`
  report, so JSON and MessagePack recipients in one room see the same data. Token-bound binary frames with trailing bytes are also refused (#2204).
- JSON fallback from a binary MessagePack or JSON payload now refuses payloads deeper than 125 containers, including items hidden by duplicate JSON object members,
  with an `unsupported_format` report. Before, the server could send a converted `GameData` frame that a JSON client rejects at its recursion limit (#2202).
- The server now refuses a `GameData`, `Signal`, or custom `connection_info` payload that has an object key starting with `$serde_json::private::`, with an `INVALID_INPUT`
  error. Before, a Rust client that turns on serde_json's `raw_value` feature could read the text of such a key as embedded JSON, and get a value that the sender did not send.
  A MessagePack payload with such a key still reaches MessagePack recipients unchanged, and a JSON recipient gets an `unsupported_format` gap (#1960).
- An application that embeds the server can now end the server's Tokio runtime while a room change is in progress, and the server's memory is freed. Before, a queued room event
  could keep the whole server in memory until the process ended (#2149).
- The built-in TLS listener now offers only X25519 and P-256 key exchange. With rustls 0.23.49 and later, a server that also offers P-384 makes each browser or OpenSSL client
  use one more round trip and about 10 times the CPU to connect. A client that supports only P-384 needs a reverse proxy (#2155).
- A client that joins, spectates, or reconnects while another player's connection is failing now sees that player in its room snapshot. Before, it could get a `PlayerLeft` for
  a player that it never saw (#2163).
- `StartGame`, `PromoteToMesh`, and the endpoint update of a running Direct host now also succeed when another player's connection ends at the same moment. Before, they could
  fail with an error, although all players that stayed in the room were ready (#2165).
- A room snapshot no longer has `game_data_codecs` and `game_data_format` for a client that did not negotiate codecs. Before, protocol v2 and v3 clients could get these
  fields for a player that reconnected after its connection failed during a join (#2167).
- Token-bound JSON and binary frames now verify their signature over the exact payload bytes. Before, a proof fingerprint could absorb a suffix of the payload in
  non-fingerprint mode, so the server accepted a modified payload (#2169).
- Compact JSON frames over the effective JSON payload cap, configured or `security.max_message_size`, are refused with `MESSAGE_TOO_LARGE` without relay or budget charge (#2170).
- Refused oversized or invalid-class JSON game-data frames no longer refresh client or room activity, so a stream of refused frames cannot keep an idle connection or room alive (#2176).
- Refused text client frames no longer refresh client or room activity, so invalid joins, signals, operations, or reconnects cannot keep an idle connection or room alive (#2177).
- A failed reconnect now keeps the socket's earlier game-data epoch, so a later join cannot reuse an epoch and sequence number that peers already saw (#2172).
- A repaired panicked join now includes both `epoch` and `seq` in the v3 `PlayerJoined` snapshot, so recipients can follow the joiner's relay tail (#2173).
- A spectator join that races the shutdown drain now either finishes before the drain starts or returns `SERVER_DRAINING` with no baseline, route, or spectator row left behind (#2174).
- A refused codec frame from a replaced socket no longer ends the reconnected player's codec stream, so the next valid stream frame still relays (#826).
- Legacy `LeaveRoom` now answers `Error` with `NOT_IN_ROOM` when the connection is not in a room, and `STORAGE_ERROR` when the stored leave fails,
  instead of sending no reply. The correlated form keeps its `OperationFailed` result (#2198).
- `BanPlayer` on a disconnected seat keeps its reconnect token claimable: reconnect answers `BANNED` while banned, and `UnbanPlayer` inside the window restores the seat (#2199).
- Error descriptions for `SPECTATOR_NOT_ALLOWED`, `SPECTATOR_JOIN_FAILED`, and `AUTHORITY_NOT_SUPPORTED` now match the actual refusal causes (#2203).

## [0.17.0] - 2026-12-20

### Added

- The experimental `tls-aws-lc-rs` Cargo feature compiles in the rustls aws-lc-rs crypto provider, and the new
  `security.transport.tls.crypto_provider` setting (`ring` by default, or `aws-lc-rs`) selects the provider at startup. With `aws-lc-rs`, the
  server offers the same cipher suites and key exchange groups as with ring. A binary without the feature refuses `aws-lc-rs` at startup.
  Release artifacts do not enable the feature (#2041).

### Changed

- **Breaking:** `protocol.enable_compact_game_data` now defaults to `true`: the #2049 window 15 measurement accepted compact frames by the #2014 rule. A client that does
  not request `compact_game_data` sees no change, `protocol.enable_game_data_codecs` alone now passes startup, and the v3 startup check of `protocol.room_code_length`
  against `security.max_outbound_message_size` reserves 26 more bytes (#2049).
- **Breaking:** `protocol.enable_game_data_codecs` now defaults to `true`: #2051 windows 17 and 18 accepted `zstd_stream` by the #2014 rule (2.3x the sustained G2 games on
  a t4g.micro). A client that does not request `game_data_codecs` never gets a codec frame, and the SDKs send without a codec to a room that has such a member. A codec
  frame sent before its sender sees such a member join does not reach that member (see "Game-data codecs" in `docs/protocol.md`). When no source sets the switch, it takes
  the value of `protocol.enable_compact_game_data`, so a config that turns compact off turns codecs off too and still starts. The v3 startup check of
  `protocol.room_code_length` against `security.max_outbound_message_size` reserves 59 more bytes for the codec profile. Library code that builds a `ProtocolConfig` with
  `enable_compact_game_data: false` must also set `enable_game_data_codecs: false`, or startup refuses it (#2051).
- Docs recommend SDK per-tick game-data batching for games that can let a message wait until the end of the tick: in #2050, a benchmark that replayed captured browser play,
  it cut the bytes that the server sends per room by 41% to 53% and doubled the sustained G32 games on a t4g.micro. `docs/development/games-per-server.md` has the results.
  Batching stays a client setting, off by default (#2050).
- A new docs page, `docs/concepts/choosing-a-topology.md`, recommends mesh sessions for rooms of 2 to 8 players and host sessions for larger
  rooms. It gives the client upload of a mesh, the server saving of a direct room (a model from #2052), and the trade-offs: each player learns
  the other players' IP addresses, and direct traffic passes no server rate limits or size caps (#2098).
- `docs/deployment.md` now gives the measured memory per connection and connection ceiling on a t4g.micro (cap `security.max_connections` at about
  12,000 there with this release, and about 7,000 with v0.16.3 and earlier), and an ENA interrupt moderation setting that gave a t4g.micro 33%
  more 2-player rooms in a replay of captured browser play with `zstd_stream` (#2040, #2084). It also says that reconnection records, about 5.5 KB
  for each disconnect within `server.reconnection_window`, add to the server's memory beyond the connection cap (#2019).
- Each connection holds less memory (#2019). On a t4g.micro, the first change below and a 4 KiB read buffer cut the RSS of each added open
  connection from about 84 KB to about 36 KB, and the host held 6,640 near-idle 2-player rooms instead of 3,750 (#2014 window 22). In a local
  heap profile of 2,000 open connections, the later changes cut an idle connection from 39.8 KB (the code after the first change, with a 4 KiB
  read buffer) to 19.5 KB.
  - The send task no longer holds nested copies of the write it bounds. The writes, their deadlines and their close reasons are unchanged.
  - The WebSocket read buffer starts at 1 KiB instead of 16 KiB, and the server zero-fills at most 1 KiB before each read. A larger frame
    still arrives whole: the buffer grows to fit it.
  - axum's upgrade task ends when it starts the connection's supervisor. The connection's tasks box their large but brief or rare steps,
    so a waiting connection does not reserve their state, and each task fits in a smaller tokio cell.
  - The Ping ticker hands each probe to the writer through a one-slot mailbox, and the close signal and probe state use a watch channel
    with one wait list. The probes, their deadlines and the close reasons are unchanged, and the first probe still waits one full interval
    after the Ping task starts.
  - A queued row is 112 bytes instead of 208, and a queue lane of control replies or generation barriers gives back its capacity when it
    drains.
  - A closing connection frees its TLS and WebSocket buffers, its queue and its staging batch when the socket's own close steps end, not
    after its room cleanup. Reconnection records are boxed, so a mass disconnect does not allocate one large new table for them. In a
    local run where 6,000 connections closed at once, the server's highest RSS fell from 25.3 KiB to 21.6 KiB per connection.
  - In a local replay of captured browser play, server CPU fell about 3.6% with the watch channel, about 1.5% with the smaller rows and
    about 2% with the smaller players (next entry). A boxed step, each Ping probe, each delivery report and a lane's first burst of two
    rows make one more short-lived allocation.
- **Breaking:** `PlayerInfo::connection_info` (self-declared peer metadata, used only by peer-to-peer games) is boxed, so each stored player
  is 136 bytes instead of 208, and a copy of a player with peer metadata makes one more allocation. The JSON wire format is unchanged. Rust
  code that builds a `PlayerInfo` now wraps the value in a `Box` (#2019).
- The built-in TLS listener holds no TLS buffer while a connection waits: it drives rustls's unbuffered API and frees each buffer when a read
  or a write drains it, where tokio-rustls kept a 4 KiB read buffer for each connection's whole life. Measured alone against the same 39.8 KB
  baseline, it cut a connection to 35.5 KB in that heap profile, and server CPU in a local replay of captured browser play was the same. The
  output buffer for a slow client stays under 256 KiB, and the bytes on the wire do not change. Set the new
  `security.transport.tls.lean_buffers` setting (`true` by default) to `false` to use tokio-rustls's buffered stream. `TlsServerConfig` has
  the new `lean_buffers` field, and `BuiltInTlsAcceptor` is the listener's acceptor (#2019).
- **Breaking:** `TlsServerConfig` has two new public fields, `crypto_provider` (#2041) and `lean_buffers` (#2019). Rust code that builds it
  with a struct literal must set them or end with `..Default::default()`.

## [0.16.3] - 2026-12-17

### Added

- The library has a codec for compact game-data frames (`protocol::compact`) and their token-binding tag (`security::token_binding`), and
  `docs/protocol.md` gives the frame layout and its hex goldens (#2049).
- The new `protocol.enable_compact_game_data` switch (off by default) lets a v3 client request `compact_game_data` and then send and receive
  game data as compact binary frames, as `docs/protocol.md` and the AsyncAPI spec describe; other clients in the room see no change (#2049).
- The new `protocol.enable_game_data_codecs` switch (off by default, needs `protocol.enable_compact_game_data`) lets a compact client request
  `game_data_codecs` and send `zstd` and `zstd_stream` codec frames. The server reads only the codec byte and the reset basis, and relays the
  codec body unchanged. The codec byte's batch bit marks a body that holds several messages; the server relays it unchanged. A codec frame goes
  only to recipients that negotiated its codec and read its format, and a `zstd_stream` frame goes only to members that joined before the
  sender's last reset; the server reports each withheld frame as an `unsupported_format` gap. `GameDataCodecResync` asks a sender for a new
  reset, at most once a second for each requester and sender. `PlayerInfo` and `SpectatorInfo` carry each member's codec ids and format to codec
  recipients, and a codec spectator takes a room index (a room that used every index refuses it with `ROOM_FULL`). New Prometheus counters count
  relayed, withheld and resync traffic. With the switch off, no wire byte changes (#2057). `docs/protocol.md` gives the SDK limits that the
  server does not read: a codec body decodes to at most `ProtocolInfo.max_outbound_message_size` (8 MiB when absent), a batch holds at most
  4,096 messages, and a sender never codec-encodes a larger payload (it can send one without a codec only within the server's own size limits).
  A failed `zstd_stream` body starts a stream recovery, and of the gap reasons only `unsupported_format` does: the others cover only `latest`
  and `volatile` frames, which never use `zstd_stream` (#2057). A connection that negotiated `game_data_codecs` always gets
  `ProtocolInfo.game_data_limits` for every encoding it can negotiate: the configured cap (clamped to `security.max_message_size`), else
  `security.max_message_size`. On a compact
  frame, the entry bounds the payload or the codec body; the compact header does not count against it. A sender uses
  `zstd_stream` or a batch only when the decoded size leaves room for compression overhead under that limit, because a stream body cannot be
  dropped once encoded (#2057).

### Changed

- Relayed game data takes no server-wide lock. The relay rate limiter keeps its per-player and per-room windows in sharded maps, and a check locks
  only its own shard for a short synchronous step. The routing gate directory is a sharded map. Each room's routing gate keeps a snapshot of the
  room's recipients, which the first relay after a route change builds and every route change clears. Limits, windows and delivery order do not
  change (#2017).
- Each relayed message takes fewer atomic operations and locks. The writer's queue wakes through one waker instead of a notification list, a
  freed slot notifies only a producer that waits, and the reliable-age watcher stays on its deadline timer instead of waking for each admission.
  Each connection keeps one idle-deadline timer instead of arming a new timer for each received frame. A delivery skips the per-connection
  statistics lookup while no connection tracks statistics, and the relay checks the sender's epoch in the same map access that advances its
  sequence. Delivery order, deadlines and counters do not change (#2018).
- The configuration recipes recommend `message_pack` game data to clients that can send binary frames: on a network-bound t4g.micro it gives
  6-9% more rooms than v3 JSON (#2042).
- Library code that builds `PlayerInfo`, `ServerMessage::PlayerReconnected` or a game-data `ServerMessage` with a struct literal must set the
  new `sender_index` field (and `class` and `key` on `GameDataBinary`); this is a 0.x minor-version break (#2049).
- Library code that builds `PlayerInfo`, `SpectatorInfo`, `ProtocolInfoPayload`, `ClientMessage::Authenticate`, a game-data `ServerMessage` or a
  compact frame with a struct literal must set the new codec fields (`game_data_codecs`, `game_data_format`, `sender_index` on `SpectatorInfo`,
  `codec`). `CompactFrameError::ReservedBit` is gone: the decoders read header bit 7 as a codec section and refuse a bad one with the new codec
  errors. The server still refuses bit 7 from a connection without `game_data_codecs`, with the same text. This is a 0.x minor-version break
  (#2057).

## [0.16.2] - 2026-12-13

### Changed

- With timer batching off (the default), the live WebSocket writer yields once to the runtime before it drains its queue while the connection has
  recently coalesced (a write with more than one frame in its last 16 writes), so frames that a runnable fan-out queues join the same flush. Under load,
  writes stay coalesced instead of falling to about one frame per write. A connection whose writes carry one frame does not yield (#2009).

## [0.16.1] - 2026-12-12

### Added

- `security.security_headers`, off by default, adds the five security headers that the origin nginx sets (`X-Content-Type-Options`, `X-Frame-Options`,
  `Referrer-Policy`, `Content-Security-Policy: frame-ancestors 'none'` and `Permissions-Policy`) to every HTTP response of the main listener, the
  WebSocket upgrade and the origin gate's refusals included (#1994).
- `security.origin_gate`, an optional origin-header gate, off by default. When it is on, every HTTP request on the main listener, the WebSocket upgrade included, gets 403
  unless the gate header (`x-signal-fish-origin` by default) carries the current or the previous secret. This lets a server behind a CDN such as CloudFront refuse direct
  requests without a reverse proxy. `exempt_loopback` admits local health probes, also on a dual-stack listener. Startup fails when a secret is missing or has anything but visible
  ASCII and inner spaces. `--print-config` redacts both secrets (#1975).
- With built-in TLS, `SIGHUP` to the server process now also reads the certificate, the key and the client CA bundle again, so a renewed certificate needs
  no restart. New handshakes get the new certificate, and open connections stay up. A failed reload keeps the running certificate and logs an error (#1975).
- `security.origin_gate.allowed_paths`, an optional list of exact paths. With it, a request that passes the origin gate may reach only those paths; any other path
  gets 404, as a proxy that routes only some locations does. Empty, the default, allows every path. Exempt loopback peers reach every path. Startup
  refuses an entry that is not an RFC 3986 request path, such as one with a query, a backslash or a broken `%XX` escape (#1975).
- The WebSocket upgrade log lines (accepted, rejected, and failed after the 101 response) now carry `probe_attempt_id` when the request has one valid
  `x-signal-fish-probe-attempt-id` header: 1 to 64 ASCII letters, digits or hyphens. Other values are not logged. This joins an upgrade probe failure to
  the server log without a reverse proxy (#1994).
- `security.origin_gate.client_ip_source` (`cloudfront-viewer-address` or `x-forwarded-for`) takes the client address from that header on a request
  that carries the gate secret, so the per-IP connection limit, the app rate budgets and the logs count each client behind a CDN, not the CDN edge.
  Startup fails when it is set and the gate is off (#1993).
- The deployment guide has a recipe for running behind a CDN without a reverse proxy: built-in TLS with `SIGHUP` reload, the origin gate, the route
  allowlist, the client address header and the security headers, the CDN viewer, origin, cache and header settings, a
  check that the viewer address header arrives, and the limits that remain (#1975).

## [0.16.0] - 2026-12-12

### Added

- The Dockerfile accepts an optional `pgo` build context of `<rust-triple>.profdata` files. With it, the amd64 and arm64 builds use profile-guided optimization,
  and a build fails when a profile does not cover every server function or does not match one. `--build-arg PGO_GENERATE=1` builds an instrumented
  server for training. Without these, the image builds as before (#1931).
- `signal_fish_websocket_flush_frames`, a Prometheus histogram of the frames each live write of queued items flushes to the socket, with buckets at 1, 2, 4, 8 and 16. Its mean
  (`_sum / _count`) shows how many frames each socket write carries; control and report writes count as 1. The JSON snapshot has the same data at
  `connections.websocket_flush_frames`, and the capacity runner records `_sum` and `_count` in every interval sample (#1928).

### Changed

- The Linux x86_64 and aarch64 release binaries and the amd64 and arm64 container images now build with profile-guided optimization. Each release trains
  its profiles from its own source; in the #1931 measurements on c6g.large and c6i.large, a PGO build cut server CPU per received message by 14-25%. The
  aarch64 Linux binary now builds natively on an Ubuntu 24.04 Arm runner, so it needs glibc 2.39, and each release attaches its profiles (`*.profdata`)
  (#1931).
- With `enable_batching` off (the default), the connection writer sends the game data already queued behind a frame with that frame, in one socket flush, not one flush
  per frame. A flush carries up to 16 frames, and the frames after the first carry up to 32 KiB. The writer never waits for more frames, and frame order does not change. A
  `latest` value already in a flush can no longer be superseded, and a close can count up to 16 frames of a flush as abandoned. A frame with less than half of its sojourn
  budget left is still written alone. In a local aarch64 measurement with 2 rooms of 16 players and jittered sends, server CPU per received message fell
  by 23%. With 2 or 4 players per room on a shared tick, CPU per received message was within noise, and p99 latency with 4 players was 0.06 ms above the
  baseline range (#1928).
- The outbound queue, the connection writer, and the ping probe now wake a task only when it has work, and delivery, close, and backpressure behavior do not
  change. In a local aarch64 measurement with 2 rooms of 16 players, server CPU per received message fell by 4.6%; with 4 players per room it was within noise (#1941).
- The delivery-contract trace recorder (feature `trace-validation`) now traces a coalesced write: `WriterStart` for its first item, `WriterFeed` for each item that joins it, and
  one `WriterDrain` per item in FIFO order. A connection with a trace recorder now coalesces as well. A feed after a close request, a new write while another owns items, and a
  drain out of order record `Unsupported` and end the projection, and a coalesced write that a close cancels records `Unsupported`. A recorder-captured coalesced write and its
  teardown are a checked-in fixture that TLC replays on pull requests (#1928).
- **Breaking:** Add the hidden `ServerMessage::GameDataRaw` variant to the Rust server API. It carries text game data with the payload as JSON text and goes on the wire as
  `GameData`, with the payload bytes as received (#1929).
- On a connection without token binding, the server now relays the `data` of a JSON `GameData` message byte for byte as the client sent it, when `type` comes before
  `data`. Key order, whitespace, and number spelling no longer change, and the server no longer builds a JSON tree for the payload. The JSON payload cap and the relay byte
  budgets charge the length of the payload as relayed, so whitespace in a payload now counts. Token-bound connections, messages with `data` before `type`, and payloads
  that repeat an object key keep the previous form (#1929).
- **Breaking:** Add the hidden `ClientMessage::GameDataRaw` variant to the Rust server API. It is the inbound form of a JSON `GameData` message whose payload the server
  keeps as received (#1929).

### Security

- Upgrade serde_json to 1.0.157 (RUSTSEC-2026-0650). A crafted text or binary message can no longer stop the server with a stack overflow (#1958).

## [0.15.0] - 2026-12-06

### Added

- Let a finalized relay-floor room promote to mesh with one fresh reciprocal WebRTC generation when every routed seat supports it (#1889).
- Export counters of accepted-socket read and write calls that move data, and their bytes, on `/metrics/prom`: `signal_fish_socket_writes_total`,
  `signal_fish_socket_write_bytes_total`, `signal_fish_socket_reads_total`, and `signal_fish_socket_read_bytes_total` (#1923).

### Changed

- **Breaking:** `ConfiguredAcceptor` yields `CountingIo<TcpStream>` so the socket counters see TLS traffic, and `VerifiedClientCertificateAcceptor` accepts a TLS
  stream over any I/O type (#1923).
- Install Codex, Claude Code, and OpenCode through their native updaters backed by one durable devcontainer volume, with an offline health check and a locked update command.
- Auto-authenticate `gh` from the same environment/`.env.local` credential as the GitHub MCP launcher.
- Add a first-rebuild export/restore path for existing Codex, Claude, OpenCode, and npm agent state.

### Fixed

- Reject a relay-to-mesh promotion if the captured roster changes or a seat loses required Mesh/WebRTC support before commit (#1889).
- Reject game names that contain only whitespace (#1847).
- Reference clients in exchange mode retry a lost unreliable probe for up to eight 50 ms attempts and acknowledge delivery on the reliable channel (#889).

### Security

- Upgrade rustls to 0.23.47 for the additional TLS 1.3 early-data record-boundary fix (GHSA-2mjx-qc3c-rqvc).

## [0.14.0] - 2026-11-29

### Changed

- **Breaking:** Add the `godot-stable` native channel profile for stable Godot engines; exhaustive `ChannelProfile` matches must handle it. It matches their IDs, ordering, and
  absent lifetime (#1240).
- Name unsupported TURN events in native transport diagnostics (#1565).

## [0.13.0] - 2026-11-27

### Added

- Let v3 binary clients negotiate gameplay delivery to one seated peer (#1803).
- Tell opted-in clients which seats can receive addressed gameplay (#1803).
- Report accepted and rejected remote browser channels to diagnose stalled P2P connections (#853, #889).
- Report SCTP credit, send windows, queued DATA, and TSN ownership to diagnose stalled native P2P transfers (#1319).
- Report session metrics scan and capture times in trace logs.
- Report native transport counters after exchange sends, including during SDP, and at failed deadlines to diagnose missing P2P receipts (#1639).

### Changed

- **Breaking:** Add the socket-only `ServerMessage::AddressedGameDataBinary` variant to the Rust server API.
- Reduce server memory used by WebSocket connections (#775).
- Publish new Signal Fish Server versions weekly when unreleased changes are ready (#1676).
- **Breaking:** Require custom coordination locks to leave no lease behind when a pending `try_acquire` is canceled.
- **Breaking:** Use Jiff timestamps and signed durations in the Rust server API. Preserve v2 and metrics timestamp bytes and the existing v2 frame budget.
- Reduce server work and memory use for repeated disconnects and bulk reconnect cleanup that removes no records (#636).
- Reduce server locking for repeated departures and unchanged player names or connection information (#636).
- Reduce server work and room-table contention when checking application room limits (#636).
- Reduce server work and memory use when starting P2P games (#636).
- Reduce server work and room-table contention when checking per-game room limits (#636).
- Reduce server memory use when a live Direct host repeats or replaces its endpoint (#1659, #636).
- Reduce server memory use, repeated connection scans, and storage work during P2P session, lobby, and failed-room cleanup and guest departures (#636).
- Pre-gather ICE for host-only clients when a mesh-preferring game can use Host/WebRTC.
- Reduce server locking and routing work during live P2P plan publication, room changes, and WebRTC signaling (#636).
- Reduce server memory used to retry delayed authority changes (#636).
- Reduce server memory used for P2P reports, room replies, room-code changes, and refused room operations (#636).
- Reduce server memory used to send live P2P join and reconnect events and skip unused Direct addresses during WebRTC recovery, including late-join baseline fallback (#636).
- Reduce server memory use for refused authority requests (#636).
- Avoid unused routing wakeups during live room changes (#636).
- Reduce server work for gameplay relays that finish after routing contention (#636).
- **Breaking:** Add an `OrderingBlocked` outcome to the public relay handoff enums for custom server integrations (#1605).
- **Breaking:** Require storage adapters to implement `lease_room_readiness` and return `bool` from `transition_room_to_lobby`.
- **Breaking:** Require custom routing coordinators to implement `lease_room_routes` for ready toggles and authority transfers; peer metadata writes also require
  `lease_room_member_route`.
- Reduce server work when checking reliable delivery deadlines across mixed and lossy gameplay backlogs (#1540).
- Reduce game-start memory use by copying only the elected Direct host address and required player names (#636).
- **Breaking:** Add native `EngineEvent::PairReady`, `EngineEvent::ChannelSendComplete`, and `EngineEvent::RemoteCandidateComplete` for pending work; exhaustive matches must handle
  them (#1510, #1512, #1516).
- **Breaking:** Require a mutable native `Engine` for `start_selected_candidate_pair_probe` (#1507).
- Reduce server heap allocations and bytes used during P2P room changes, and avoid recipient storage growth in broadcasts with excluded players (#1469, #1470).
- Reduce room-change scans on busy servers and allocations during live WebRTC signaling (#1465, #1466, #1467).
- Reduce server heap allocations during large P2P readiness snapshots, conditional room replies, and WebRTC room and host checks (#1459, #1460, #1461).
- Reduce server memory use during P2P reconnects, replies, signaling, and game starts (#1454, #1455, #1456, #1457).
- Reduce server memory use for live P2P game starts, joins, reconnects, and ready-state updates (#1450, #1451, #1452).
- Reduce memory used for live P2P plan publications, ready toggles, lobby entry, and status reports from custom coordinators (#1446, #1447, #1448).
- Reduce roster lookup costs for live P2P starts and updates, and reduce readiness costs for large room snapshots (#1442, #1443, #1444).
- Reduce CPU and memory use during live P2P host plan updates, guest departures, and WebRTC signaling (#1437, #1438, #1439).
- Reduce memory used by live P2P room events and repeated Direct host endpoint reports (#1432, #1433, #1434).
- Reduce server heap allocations for P2P transport reports in small and large rooms (#1430, #636).
- Reduce peer lookup work during conditional room publications (#1423).
- Reduce temporary memory use and peer lookup work for live P2P starts, joins, and session-plan updates and mesh departures (#1412, #1413, #1414, #1416, #1417, #1418).
- Reduce temporary memory used for live P2P ready toggles, lobby entry, and ICE lists (#1408, #1409, #1410).
- Reduce memory used for live P2P seat fills, session version tracking, and reconnect-token checks (#1404, #1405, #1406).
- Reduce memory used for live P2P room lookup, ICE preparation, and session capability snapshots (#1400, #1401, #1402).
- Reduce memory used for rejected P2P starts, lobby readiness snapshots, and application UUID lookups (#1396, #1397, #1398).
- Reduce live P2P signaling, roster snapshot, and game-start memory use (#1392, #1393, #1394).
- Reduce memory used to start P2P sessions and publish join, reconnect, and peer membership plans (#1371, #1376, #1377, #1384, #1385, #1386, #1388, #1389, #1390).
- Reduce memory used for P2P host departures and Direct host endpoint updates (#1380, #1381).
- Reduce memory used to retain reconnect claims and player names (#1382).
- Reduce memory used to replan sessions after players leave rooms with spectators (#636).
- Reduce memory used for player and spectator departures in rooms with large spectator rosters (#636).
- Reduce CPU work when sizing JSON gameplay strings and integer arrays (#636).
- Reduce memory retained by completed-session history (#636).
- Reduce dashboard collection and history update costs (#636).
- Reduce memory used by full reconnection replay buffers (#636).
- Reduce memory used to join rooms as a player or spectator and transfer room authority (#636).
- Reduce game-start memory use in rooms with spectators (#636).
- Reduce memory used by lobby promotion and readiness checks before and after game start (#636).
- Reduce memory used to capture a disconnected player for reconnection (#636).

### Fixed

- Restore the previous room, relay state, and coordinator route when `assign_client_to_room` cannot publish an assignment, without reusing a relay stamp (#1826).
- Reject addressed binary game data to a target without a committed room route and return an invalid-input error (#1823).
- Upgrade `url` to 2.5.9 across every audited dependency graph.
- Accept null token-binding fingerprints in the protocol schema and remove a misleading nullable shutdown retry hint (#826).
- Accept null authority and response reason fields in the protocol schema (#826).
- Accept null WebRTC SDP in the protocol schema for room joins and game starts (#826).
- Accept null relay client IDs in the protocol schema (#826).
- Describe raw v2 protobuf and rkyv gameplay frames in the protocol schema (#826).
- Refuse new TCP connections on the TLS port during WebSocket shutdown grace (#826).
- Refuse new plain TCP connections before accepted HTTP connections start draining (#826).
- Finish embedded server shutdown when an HTTP peer stops responding (#826).
- Honor the first shutdown grace deadline across callers and keep the wait finite (#826).
- Finish shutdown early once all WebSockets and pending upgrades have ended (#826).
- Start WebSocket shutdown when a peer disconnects or a socket task fails, even while room cleanup waits (#826).
- Release closing WebSockets waiting on an unsupported room operation error (#826).
- Let closing WebSockets stop waiting for replies to refused ready and start commands (#826).
- Keep the current join settings when the authority's WebSocket closes before a room access change is admitted (#826).
- Keep room bans in place when the authority's WebSocket closes before an unban is admitted (#826).
- Keep the existing room code when the server closes the requester's WebSocket before admitting a rotation (#826).
- Cancel a queued player kick when the server starts closing the authority's WebSocket (#826).
- Cancel queued player bans and release failed-ban reply waits when the server closes the authority's WebSocket (#826).
- Cancel a queued room authority transfer when the server starts closing the initiating WebSocket (#826).
- Release the room code when a queued creation is canceled on WebSocket close so a fresh socket can retry (#826).
- Release a queued room restore when its WebSocket closes so a fresh socket can retry the reconnect (#826).
- Cancel a queued spectator join when the server closes its WebSocket before admission (#826).
- Cancel a queued join to an existing room when the server closes the player's WebSocket before admission (#826).
- Report a disconnect when teardown removes a spectator after close cancels their queued leave (#826).
- Preserve a player's ability to reconnect when the server closes their WebSocket before admitting a queued room leave (#826).
- Release closing WebSockets that are waiting to reply to a Ping (#826).
- Cancel pending room authority requests when the server requests a WebSocket close (#826).
- Cancel ready and start commands waiting for room access when the server requests a WebSocket close (#826).
- Cancel gameplay relays waiting for the sender's lifecycle, admission, routing, or send order when the server requests a WebSocket close (#826).
- Let closing WebSockets stop waiting to refresh activity from incoming frames (#826).
- Prevent pending error replies for rejected WebSocket frames from delaying disconnect cleanup (#826).
- Cancel queued peer metadata updates and let closing WebSockets stop waiting for metadata refusal replies (#826).
- Release closing connections that are waiting to process a P2P transport report (#826).
- Let WebRTC signaling and transport reports finish when the sender disconnects during slow peer cleanup (#826).
- Close connections promptly when the server is busy and cannot send an optional farewell (#826).
- Cancel pending WebRTC signaling and P2P transport reports when the sender disconnects, including offers waiting for socket access and replies waiting for the sender's route
  (#826).
- Fix the protocol schema to accept a null relay client ID, as the server already does (#826).
- Correct reconnect examples to include the restored player and the v3 reconnect token (#826).
- Allow the existing null values for optional join fields in the protocol schema (#826).
- Exclude multicast and limited broadcast IP destinations from Direct host selection, while preserving DNS labels (#1663).
- Exclude numeric zero-address aliases from Direct host election and use a usable peer or relay fallback (#1658).
- Return an error when an admitted WebRTC signal cannot reach its target (#1645).
- Keep P2P host selection stable for players with no stored join time (#1642).
- Report failed WebRTC routing checks so peers can retry signaling (#1640).
- Preserve router refusal replies and command order when an embedding caller is canceled (#1637).
- Keep native graceful shutdown registered until its final control replay is handed off (#1145).
- Preserve relay refusal replies and command order when an embedding caller is canceled (#1635).
- Preserve Ping replies and control refusals, and keep authority replies, ready changes, and game-start plans in source
  order after a server caller cancels its wait (#1628, #1630, #1633).
- Preserve room-setting results and source order after a server library caller cancels its wait (#1626).
- Keep live P2P signaling moving while refused room-setting replies wait on a slow requester (#1625).
- Keep healthy P2P signaling moving while a failed leave waits for its error reply (#1621).
- Keep native P2P setup responsive while failed peer connections close (#1622).
- Keep healthy P2P signaling and transport reports moving during slow peer delivery (#826, #1619).
- Keep offers between healthy P2P peers moving while another target waits for outbound capacity (#1617).
- Keep healthy peers signaling while another peer waits for an authority refusal, signal refusal, or metadata error reply (#826, #1612, #1613).
- Preserve accepted reliable relay frames and their sender order across canceled or overlapping sends, and avoid extra heap use in compatibility relays (#1604, #1605).
- Keep authority transfers and reconnect roles consistent when a peer disconnects (#1602, #1603).
- Complete admitted player kicks and room-code changes after caller cancellation, and keep kick replies on the original connection (#1598, #1599).
- Keep a busy player removal from delaying removals in unrelated matches (#1600).
- Recover exact live P2P departures through cleanup failures and queued leaves, share repeated teardown, and prevent closing sockets from joining new rooms or removing restored
  peer routes (#1594, #1595, #1596).
- Retry delayed authority notifications after maintenance publication fails (#1592).
- Preserve P2P reconnect retries and authority updates, and complete pending room cleanup after recovery fails (#1590). Keep an existing reserved seat available when reconnection
  fails.
- Keep failed P2P joins retryable and reclaim rooms after initial publication or storage rollback fails (#1591).
- Close peers in deleted P2P rooms when advisory routing is busy (#1585).
- Close incomplete P2P joins and reconnects without repeating room events when server recovery fails (#1587, #1588).
- Recover the live P2P host after a successful leave ends in a server error (#1586).
- Close inactive and deleted-room peers, and recover abandoned room codes, while unrelated room cleanup waits (#1581, #1582, #1583).
- Free seats left by failed disconnect cleanup while other room cleanup waits (#1578).
- Release expired replay buffers while live matches continue (#1577).
- Close inactive connections on time when the server cannot deliver a farewell (#1579).
- Retry P2P host replacement on schedule while unrelated room cleanup waits (#1573).
- Keep live room operations available when cleanup waits for reconnect state (#1574).
- Finish native TURN gathering when the initial allocation fails so peer setup can continue to fallback (#1575).
- Keep live P2P host recovery and reconnects moving when room cleanup or storage is slow (#1566, #1567, #1568). Reclaim abandoned rooms independently, including during shutdown
  drain.
- Keep live peer recovery moving when busy rooms delay seat removal, reconnect expiry, or deleted-room teardown (#1561, #1562, #1563). Keep peer recovery responsive through slow
  seat removals and room reads.
- Keep live P2P lobby entry on a stable roster and avoid false lobby events after room removal or game start (#1557, #1558).
- Keep delayed inbound traffic from refreshing activity for a changed connection (#1559).
- Keep live lobby readiness stable while a player route is removed (#1553).
- Preserve authority-transfer refusal codes and reject transfers involving peers that are no longer routed in the room (#1554).
- Preserve reconnect peer metadata when delayed connection-info updates outlive their live route (#1555).
- Keep P2P host recovery moving while expired connections wait for teardown (#1547).
- Preserve room authority and lobby state when a delayed request outlives its live membership (#1548, #1549).
- Keep room cleanup and P2P host recovery moving when another room or connection is busy (#1543, #1544, #1545).
- Recover native SCTP receive credit after lost gameplay packets (#1536).
- Release native receive capacity in the correct order when handling gameplay (#1537).
- Keep blocking native sends within whole-message buffer capacity and allow one oversized message on an empty channel (#1538).
- Retry failed P2P host replacement during room maintenance without waiting for another player action (#1539).
- Keep queue metrics waits from blocking connection liveness updates (#1541).
- Keep queued native P2P gameplay active during established SDP work, retain bounded transport diagnostics,
  and resolve fallback promptly after rejected SDP (#1525, #1527, #1531, #1532, #1533).
- Avoid false or stalled browser P2P fallback when channel-open events wait behind output (#1526).
- Keep established native gameplay available during pending SDP and avoid rebuilding links with queued readiness (#1521, #1522).
- Send browser P2P offers and answers before ICE, and keep held ICE from blocking unrelated input (#1520).
- Keep live native P2P gameplay, relay input, and keepalive responsive during pair creation, SDP work, channel readiness checks, exchange sends, live ICE, and old-link retirement
  (#1510, #1512, #1515, #1516, #1517). Preserve signal order and queued gameplay while setup is pending.
- Resume accepted native P2P messages and receive-credit replies when callback polling restarts (#1508).
- Cancel native P2P candidate queries when their link retires so retries release old connections (#1507).
- Preserve accepted P2P transport reports and WebRTC signals after caller cancellation (#1428, #1429).
- Stop unrelated connection logs from inheriting room-departure fields (#1425).
- Count each reserved control frame once when room publication or P2P status delivery is canceled (#1421, #1422).
- Count canceled P2P publication frames when cancellation interrupts queue reservations (#1419).
- Keep active and completed session lists consistent when rooms close during a metrics request (#1353).
- Keep room counts and occupancy percentiles consistent in each in-memory dashboard sample (#1349).
- Preserve replay loss when Rust embedders clear buffered room events (#1347).
- Retry interrupted heartbeat updates so active rooms can renew their expiry window (#1344).
- Preserve authority-transfer results and room order after caller cancellation (#1342, #1631).
- Notify room peers when cleanup removes authority after a failed departure (#1339).
- Publish committed authority changes even when the request response cannot be sent (#1337).
- Reject invalid authority transfers and store valid transfers before announcing the new authority (#1334).
- Commit the Lobby state before sending an early readiness event (#1330).
- Keep rooms in Waiting until a stored seated member is actively routed (#1328, #1332).

## [0.12.0] - 2026-10-31

### Added

- Add native reference-client channel selection that stops new sends on failed links (#1291).
- Add an experimental native reference-client profile for Godot negotiated channels with exact binary packet events (#1240).
- Relay live room events and gameplay to read-only spectators (#1137).
- Add attributed opaque relay probes for v2 and mixed v2/v3 reference-client runs (#678).
- Add browser reference-client MessagePack relay support for protocol v2 and v3 (#678).
- Find a published live room by application, game, and room code beyond the session-list limit (#992).
- Report reference-client peer and channel state at P2P timeouts, incomplete gameplay exchange timeouts, and before failed links are removed, including bounded browser state
  history and SDP, ICE, and DTLS progress plus native and browser receipt admission counts and browser SCTP error details (#853, #889, #1019).

### Changed

- Reduce room-join allocations when checking ASCII player names (#636).
- Reduce temporary allocations during room checks and expiration (#636).
- Reduce memory allocation when checking room members before game start (#636).
- Reduce dashboard refresh copies and keep history storage within its sample limit (#636).
- Reduce memory allocation when reading room state and publishing lobby readiness snapshots (#636).
- Reduce spectator admission copies while preserving room and spectator snapshots (#636).
- Reduce allocations when selecting a session host and publishing session peer lists (#636).
- Reduce server latency metric memory and keep routine timing updates free of allocations (#1285, #636).
- Reduce room-event copies when no player needs reconnect replay (#636, #1277).
- **Breaking:** Native reference-client consumers must set `channel_profile` in settings literals and handle binary channel events, the receive-rejection `failure` field,
  channel-close observations, and generation fields on connection, channel-open, and received-message output events.
- Bound active-session response storage and reduce room percentile query memory and dashboard-history sizing work (#636).
- Reduce capacity-run send preparation, receipt collection, analysis work, replay allocations, churn index size, and retained stream, recipient, sender-identity, sparse-latency,
  and unused record storage (#636, #775).
- Add clock anchors to capacity generator lag reports (#1009).
- Add native SCTP, transport, and actual channel settings to gameplay diagnostics, with bounded waits and explicit partial results on busy links (#1240, #1244, #1287).
- Reduce native gameplay send allocations by reserving the required fragment count (#636).
- Reduce native gameplay receive copies and retained storage for small messages and reordered packets (#636, #1229).
- Reduce delivery-report and retained-gap lookup work in both reference clients (#1192, #1194).
- Reduce native recovery work when partial-reliability messages leave large sequence gaps (#1187).
- Reduce native receive work when partial-reliability recovery discards fragmented gameplay (#1182).
- Reduce native gameplay fragment insertion work for ordered and unordered messages (#636, #1191).
- Reduce native gameplay completion work for fragmented unordered messages (#1175).
- Reduce native gameplay receive work for complete unordered messages and packet-limited acknowledgments (#1171, #1172).
- **Breaking:** Rust callers that construct `ServerMessage::PlayerReconnected` must set its optional `player` field.
- Reduce native gameplay fragment completeness work for delayed or reordered packets (#1168).
- Reduce native gameplay queue work for packets received or sent in order (#1164).
- Reduce reliable relay deadline lookup work for queued gameplay (#1160).
- Reuse the browser binary gameplay decoder across messages (#636).
- Reduce browser gameplay receive allocations with reusable bounded storage (#1157).
- Reduce relay queue scan work when batching is enabled (#1155).
- **Breaking:** Custom message coordinators must support explicit spectator lifecycle frames and observer publication.
- Expose native reference-client channel receipt diagnostics through the engine API.
- Preserve native reference-client receive-limit, channel-closure, and first terminal connection observations (#1264).
- Show which native peer channels retain application messages in shared receive-budget diagnostics (#1264).
- Include browser channel totals and probe validation counts in exchange timeout diagnostics (#889).
- Reduce memory and lookup work in capacity collection, delivery validation, churn schedules, artifact export, and replay (#636, #775).
- Update Tokio to 1.54.1 after 1.54.0 was withdrawn.
- Update Unicode normalization to 0.1.26.
- Remove temporary payload allocation when measuring JSON gameplay, signaling, and peer metadata bytes (#636).
- Reduce dashboard room-query allocations and release room locks before percentile sorting (#636).
- Reduce the cost of average timing queries in the Rust library (#636).
- Reduce memory allocation when recording server response and WebSocket round-trip timings (#636).
- **Breaking:** Require Rust 1.94.0 or newer to build from source with the current dependencies.
- **Breaking:** Rust library callers using `EncryptionError::Base64Decode` must use base64 0.23.
- **Breaking:** Opaque reference-client sends now include an application sender header; upgrade both probe clients (#678).
- **Breaking:** Native MessagePack runs now encode valid payloads and emit decoded receipt values instead of base64 wrappers (#678).
- Refresh running Direct session plans immediately when the host changes or loses its endpoint (#947). **Breaking:** Rust library callers must use `handle_provide_connection_info`
  through `Arc<EnhancedGameServer>`.

### Fixed

- Repair repeated readiness on restored public Rust rooms so duplicate ready entries do not block game start (#1320).
- Keep public Rust Room authority flags consistent after restoring room state (#1317).
- Require complete, consistent member readiness before public Rust Room game starts (#1315).
- Keep active rooms alive after player metadata changes through Rust storage APIs (#1309).
- Keep rooms alive after lobby, ready, authority, and game-start changes through Rust Room and storage APIs (#1306).
- Refuse overlapping player and spectator roles in public Rust room admission (#1304).
- Refresh public Rust room activity after successful player joins and departures so expiry starts from that change (#1302).
- Keep public room admission readiness and authority consistent, and refuse ready toggles for absent members (#1300).
- Reject absent-player authority assignments without changing the room (#1298).
- Reject duplicate player and spectator admissions without replacing members or inflating session join counts (#1296).
- Preserve server shutdown close reasons while inbound traffic is still arriving (#1295).
- Preserve player readiness when the public room API enters the lobby (#1293).
- Keep the original physical generation on native gameplay and connection output after link rebuilds (#1283).
- Wait for the requested native P2P rebuild before reporting success after relay fallback (#1282).
- Keep native gameplay charged to the receive budget until its output is flushed or discarded (#1280).
- Exclude terminal native reference-client links from the connected-pair count (#1276).
- Preserve reliable and ordered native gameplay after large expiry backlogs (#1271).
- Report native associations as drained only after shutdown work and unread gameplay finish (#1272).
- Stop expired ordered native gameplay before its first transmission (#1269).
- Clear native graceful-shutdown reset state after final reads and stops (#1263).
- Apply native send-buffer limits to empty text and binary messages (#1260).
- Keep capacity missing-delivery counts within recorded sends when a receipt has an out-of-range sequence (#1252).
- Preserve native negotiated-channel reliable packets that arrive during startup (#1250).
- Count every misrouted delivery from unexpected senders in capacity reports (#1243).
- Preserve unread native gameplay between shutdown acknowledgment and final completion (#1239).
- Complete native graceful shutdown before queued shutdown retries (#1237).
- Preserve native graceful shutdown retry deadlines when a peer repeats its shutdown request (#1235).
- Preserve native channel reset retry limits and deadlines when a peer reports a busy request (#1233).
- Release native sent gameplay storage after selective acknowledgment or abandonment (#1230).
- Keep native receive credit correct when accepted gameplay crosses full-width limits (#1231).
- Keep native gameplay sending after messages are abandoned at a closed receive window (#1227).
- Keep native receive-byte accounting exact when ordered reassembly rejects duplicate fragments (#1223).
- Count empty native data-channel messages as zero application bytes in traffic statistics (#1219).
- Disable Nagle on native reference-client sockets so small relay frames can send promptly (#1217).
- Preserve leading BOM characters in browser MessagePack gameplay strings (#1215).
- Keep repeated native data-channel close successful after completed reset (#1214).
- Bound native chunk-cursor reads by the remaining message size (#1213).
- Apply native chunk-array message limits to each message instead of the whole array (#1210).
- Close late browser data-channel announcements after their peer link retires (#1211).
- Keep native gameplay fragments within custom packet and chunk sizes (#1205, #1206).
- Preserve native gameplay retransmission with full-width packet settings (#1208).
- Include the next browser relay frame in the local send-buffer limit (#1207).
- Preserve streams on small reset budgets and reject zero-budget writes before consuming gameplay (#1201, #1203).
- Recover native incoming gameplay after fragment loss independently of local send ordering (#1199).
- Split native stream-reset requests to fit supported packet and chunk sizes (#1200).
- Retain selected ICE route details, transport transitions, and ICE errors in browser diagnostics (#853, #889).
- Reject reference-client gameplay that an earlier exact report already marks as dropped (#1196).
- Keep native recovery packets within the transport size when losses span many ordered streams (#1197).
- Retain browser connection details when initial offer creation fails (#853).
- Keep empty native SCTP writes from blocking later ordered messages (#1190).
- Preserve native channel close notifications when remote admission waits until channel retirement (#1188).
- Release browser negotiation backlog when peer links retire so repeated replacements keep gameplay active (#1183).
- Preserve native ordered gameplay sequence progress when stream reset completes during graceful shutdown (#1184).
- Refuse new native streams when graceful shutdown starts (#1145).
- Preserve unread native ordered gameplay across stream sequence wrap (#1178).
- Report exact remaining bytes for native chunk-array sources (#1177).
- Report native streams as unwritable when graceful shutdown starts (#1145).
- Preserve native message completion order when ordered fragments arrive late (#1170).
- Restore current peer metadata to room observers in reconnect notifications (#1167).
- Acknowledge duplicate native gameplay packets immediately after lost acknowledgments (#1165).
- Keep native gameplay acknowledgments within the transport packet size during heavy reordering (#1163).
- Preserve native gameplay acknowledgments across packet sequence wrap and large sequence gaps (#1158).
- Reject capacity replay sends before their schedule or outside their recorded connection lifetime (#1159, #1162).
- End retained native channel streams when peer close is canceled (#1156).
- Keep native peer close responsive when its command queue is full (#1154).
- Close reference-client gameplay links and cancel pending room sends when the client leaves a room (#1150).
- Close retained native data-channel handles and release their send capacity when the peer connection closes (#1151).
- Recover native graceful shutdown after the final completion packet is lost (#1147).
- Drain admitted native gameplay during graceful shutdown and release receive space when applications read or stop streams (#1145).
- Complete native graceful shutdown when the final gameplay acknowledgment arrives in SHUTDOWN (#1143).
- Resolve browser relay fallback immediately when remote SDP setup fails (#1144).
- Close native gameplay channels and release blocked sends when DATA or shutdown recovery reaches its retry limit (#1140).
- Restore browser exchange error reports after a peer link restarts (#1141).
- Prevent delayed packets from reopening closed native gameplay transports (#1138).
- Enforce workload, planned raw event bytes, retained event, and archive replay budgets for capacity runs (#775).
- Close native gameplay channels when stream reset retries expire (#1133).
- Report native peer closure after a fatal socket error, including before channel admission (#1134).
- Reject native sends after shutdown and return blocked-send closure errors without a polling delay (#1135).
- Report native gameplay link failure when handshake retries expire before channel admission (#1131).
- Close pending native gameplay channels when the SCTP handshake fails (#1128).
- Release native channel send capacity when unreliable gameplay is abandoned (#1124).
- Preserve native gameplay backpressure across repeated reads (#1125).
- Reject queued gameplay after room leave without charging relay bytes (#1119).
- Preserve native gameplay during peer resets and first sends on negotiated channels (#1121).
- Keep embedded-server gameplay in its original connection when a player reconnects (#1117).
- Keep v3 peer transport updates off v2 connections after a concurrent reconnect (#1108).
- Preserve admitted browser gameplay payloads when a peer-link timeout occurs while output waits (#1099).
- Hold queued native gameplay probes when a returning peer re-arms the exchange release gates (#1097).
- Keep native send-buffer counts correct when setup or empty messages are acknowledged (#1095).
- Deliver accepted native gameplay before reporting transport-driven data-channel closure (#1093).
- Reject native gameplay sends until the data-channel handshake completes (#1091).
- Release blocked native sends when their data channel closes and report closure before buffer pressure (#1088).
- Preserve existing native gameplay channels when a new channel requests an occupied stream ID (#1085).
- Open native channels created after connection and close stalled handshakes at the configured deadline (#1086).
- Report reference-client relay fallback immediately when initial peer negotiation fails (#1087).
- Keep valid native channels opening when another deferred channel fails or closes before connection (#1081).
- Allow native data channels to use the last valid stream ID within the negotiated limit (#1079).
- Release failed native channel creations so a later channel can reuse a free stream (#1080).
- Send accepted native gameplay input before closing its data channel (#1076).
- Preserve timely reference-client gameplay receipts when payload decoding or receive admission crosses the deadline (#1073, #1074).
- Deliver final native gameplay input before reporting a remote data-channel reset (#1075).
- Preserve timely native gameplay receipts through link loss, negotiation timeout, and ordinary retry (#1070).
- Report native channel loss before a remote reset completes so relay fallback can proceed (#1071).
- Preserve server transport-status order when library callers report concurrent changes (#1068).
- Keep timely browser gameplay receipts when a peer-link timeout occurs while output waits (#1066).
- Read queued native keepalive replies before a slow peer retry causes a false connection timeout (#1067).
- Keep browser reference-client sessions connected when timely server replies wait behind gameplay output (#1062).
- Stop browser reference-client gameplay when live channel or peer state closes before its callback (#1055).
- Stop native reference-client gameplay after pair loss or live sibling-channel closure while preserving input queued before its own graceful channel close (#1053, #1059).
- Switch browser reference-client pairs to relay fallback when a required data channel starts closing (#1051).
- Stop native reference-client deferred gameplay probes after observed channel or peer-connection loss (#1049).
- Prevent reference clients from forming WebRTC pairs after they observe a required-channel or peer-connection failure (#1046).
- Apply queued reference-client room updates before reporting success so new peers and restored links are not skipped (#1041).
- Keep reference-client relay sends and receipts within the run window, including slow payload preparation and socket writes (#1037, #1039).
- Resend reference-client gameplay probes on replacement peer links so lost old-link probes can recover (#1035).
- Count timely queued reference-client receipts and valid pending sends within their exchange windows, including after room restore (#1031, #1033, #1034).
- Keep late browser reference-client exchange receipts from reporting success after the run deadline (#1029).
- Stop browser reference-client exchange retries at the run deadline so late sends cannot report success (#1027).
- **Breaking:** Keep old signaling from disrupting reference-client peer retries; upgrade both retry-enabled endpoints together (#1022).
- Stop retired browser reference-client signals from reaching replacement peer links (#1015).
- Let browser reference-client pair retries recover from stalled negotiation before the connection deadline (#1013).
- Keep browser reference-client relay traffic and other peers moving during stalled negotiation, and prevent false run failures and false fallback reports at the run deadline
  (#1011).
- Discard native reference-client deferred connections when peers leave or session plans remove them (#1010).
- Keep native reference-client relay sessions responsive when data-channel exchange sends fail or stall across peers (#1000, #1002, #1003, #1025).
- Keep browser crippled-ICE runs on relay fallback when peer SDP includes ICE candidates (#999).
- Preserve JSON object keys and numeric key conversion in browser MessagePack relay payloads on v2 and v3 (#996).
- Keep browser opaque relay sessions connected when mixed-room senders use JSON fallback (#994).
- Retry native and browser reference-client game starts when players become ready again (#990).
- Give native reference clients the full Pong response window after a slow successful Ping write (#987).
- Reject native reference-client WebSocket writes that finish after their write or handshake window expires (#985).
- Keep native reference-client handshake deadlines active while reading buffered WebSocket control frames (#983).
- Reject native and browser reference-client WebSocket connections once the connection wait expires (#981).
- Discard late reference-client peer setup results without disconnecting working peer links (#979).
- End native and browser sessions after failed signaling writes, and stop stalled native WebSocket writes (#976).
- Keep reference-client handshakes and browser output within one 20-second window per command (#974).
- Keep native and browser peer setup within one connection window per session plan (#972).
- Keep native relay traffic, retries, and run deadlines working after stalled WebRTC negotiation (#961).
- Keep browser relay traffic, retries, late connections, and run deadlines working during stalled negotiation (#960, #969).
- Use rustls 0.23.46 for corrected TLS session handling in the server and native reference client.
- Report browser reference-client channel closure immediately when the channel closes before handler registration (#955).
- Fix the library starter so applications can compile it, drain on Ctrl+C, and report signal setup failures (#951).
- Fix false native peer connection reports from delayed data-channel open events (#948).
- Discard old native and browser peer-link traffic when a fresh room membership arrives (#937).
- Report native and browser reference-client recovery when new session plans replace established peer links, even after the connection wait expires (#930).
- Keep browser reference-client connection and run deadlines stable when the system clock changes (#929).
- Keep browser reference clients running until replacement peer links connect or time out (#925).
- Restore native peer links through opt-in remote retries after the original connection wait expires (#923).
- Restore browser/native peer links through opt-in retries without early fallback or lost close events (#921).
- Bound native closed-channel memory and preserve messages queued before channel registration (#919).

## [0.11.0] - 2026-10-12

### Added

- Report browser reference-client channel state when P2P establishment times out (#853).
- Add `--print-config-evidence` to fingerprint loaded settings without exposing secrets and attach host config and binary evidence to external capacity runs (#776).
- Add opt-in native reference-client reconnect controls that restore room and transport state, preserve player identity, and rotate the reconnect token (#741).
- Metrics: new Prometheus gauges expose live rooms, seated occupants, pending publications and reconnections, retained replay state, and the maintenance-sweep count and last
  duration (#648).
- Metrics: `GET /metrics/sessions` (and `/v1/metrics/sessions`) exposes one bounded, bearer-gated record per room — identity, lifecycle counts, close reason — for live and
  completed sessions (#708, #763).
- Metrics: `/metrics/sessions` records now also report transport outcome, negotiated protocol versions, per-session traffic, and authority transfers, and the endpoint accepts
  `?since=<seq>` and `?applicationId=<uuid>` filters (#766).

### Fixed

- Preserve native channel reopening and ordered delivery through repeated resets or lost acknowledgments (#872).
- Preserve negotiated delivery modes when native reference clients send replies on peer-opened data channels (#911).
- **Breaking:** Reject incorrect required-channel delivery modes in the native and browser reference clients; custom peers must use ordered unlimited-retry `reliable` and unordered
  zero-retry `unreliable` channels without lifetime limits (#911).
- Clear stale peer plans and Direct endpoints when no remaining player can host the session (#907).
- Switch the native reference client to relay fallback when a remote peer closes or its channel driver stops (#905).
- Keep cleanup and connection timers alive when large configured periods exceed the platform clock range (#897).
- Reject generated room-code lengths that cannot fit room request or reply frames.
- **Breaking:** Reject invalid token-binding subprotocol names at startup; use a valid ASCII HTTP token on the server and clients (#895).
- Name missing peer and channel exchanges in reference-client failure messages (#889).
- Report the native reference client's actual nominated ICE path, including peer-reflexive addresses (#892).
- Preserve fresh room memberships when expired reconnect cleanup resumes (#890).
- Keep spectator rosters and reconnect replay correct after detach panic recovery (#887).
- Keep the native reference-client watchdog and failure exits active when stderr blocks or closes (#883). Preserve bounded panic diagnostics and backtraces on exit code 101, with
  symbol resolution outside the exit deadline.
- **Breaking:** Stop the native reference client on stdout failure and keep its watchdog active when stdout blocks; drain stdout continuously and handle exit code 3 (#882).
- **Breaking:** Report failure and clean up the browser reference client when input or output backlogs fill; drain stdout and stderr continuously and handle exit code 3 (#879).
- **Breaking:** Bound reference-client incoming messages and fail overloaded P2P links; split payloads larger than 64 KiB and handle native receive-limit failures (#878).
- Bound native reference-client channel announcements when a peer repeats required labels (#876).
- Release native reference-client channel tasks when peers leave or the engine stops (#874).
- **Breaking:** Reference clients now close unsupported remote data channels; use only `reliable` and `unreliable` with these clients (#870).
- Keep working reference-client data channels when a peer announces a duplicate channel label (#869). **Breaking:** Native client library callers must now await
  `Engine::store_remote_channel`.
- Preserve reconnect retry tokens when the socket is marked for closure before the response commits (#867).
- Keep reconnect snapshots within the outbound frame limit by retaining the fitting replay suffix (#864).
- Keep reference-client P2P negotiation running after a buffered ICE candidate is rejected (#863).
- Preserve embedded-server reconnect retry tokens when the response receiver closes before commit (#858).
- Require valid peer and channel probes before reference clients report exchange success (#856).
- Restart client exchange after peer reconnect or rejoin; duplicate announcements keep completed exchange (#851).
- Preserve player handshake retry budgets when concurrent requests fill the application limit (#849).
- Accept HTTP/2 WebSocket connections on the supported signaling routes, including token-bound clients (#845, #846).
- Preserve active HTTP responses during graceful shutdown (#843).
- Use the official GHCR coturn image for the TURN profile to avoid Docker Hub pull limits (#841).
- Clean up canceled client admission, log admission failures, and keep WebSocket connections tracked through cleanup after supervisor failures (#839). **Breaking:** Rust embedders
  must handle the new `RegisterClientError::AdmissionFailed` variant in exhaustive matches.
- Keep live WebSocket connections tracked through teardown when their caller is canceled (#835).
- Enforce reliable delivery deadlines while priority control traffic keeps the socket writer busy (#832).
- Prevent duplicate delivery reports after a canceled socket write when the recipient resumes reading during teardown (#833).
- Apply the configured write deadline to idle delivery reports so a stalled recipient cannot block the socket writer beyond that budget (#830).
- Stop sending later gameplay frames after a canceled socket write when a player is kicked or rate limited (#827).
- Reject signed connect-token claim arrays that do not match the documented JSON object format (#823).
- Redact native and browser reference-client frame errors so malformed replies cannot expose room tokens (#819).

### Security

- Limit remote ICE candidate count and payload size in the native and browser reference clients (#861).
- Remove session credentials from logs and Debug output, and stop rejected-frame diagnostics from quoting client values (#836).
- Reject weak tenant verification keys and forged connect tokens (#821).

## [0.10.0] - 2026-10-06

### Added

- Native reference client: `--game-data-format message_pack` (#741). The standard v3 binary encoding joins `json`, `rkyv`, and `protobuf` in the reference client's negotiation
  surface. The CLI token matches the wire token, the payload relays as untouched bytes in the strict v3 binary envelope, and a deployment whose `ProtocolInfo` omits `message_pack`
  is refused before any room is touched, with the refusal naming `protocol.enable_message_pack_game_data` (the encoding ships enabled by default; the knob is opt-out).
- Metrics: WebSocket egress bytes and outbound-queue posture gauges on the Prometheus endpoint (#648, #636 C2). `signal_fish_websocket_egress_bytes_total` counts the application
  payload bytes actually written to client sockets — the recipient-side fan-out twin of the sender-side `signal_fish_relay_bytes_total`. `signal_fish_websocket_queue_depth` (items
  resident across all classified outbound queues) and `signal_fish_websocket_queue_oldest_age_milliseconds` (age of the oldest resident item) are sampled at scrape time and never
  maintained on the write path. The capacity runner records all three plus the ingress counter in every interval resource sample, so run artifacts carry the fan-out amplification
  pair and the queue backlog evidence next to the delivery counters. Queue-posture reads accumulate with saturating arithmetic and the egress counter covers the immediate-send path
  (admission refusals, the teardown final report flush, slow-consumer farewells, and min-protocol refusals) as well as the queued write leaf.
- Capacity runner: a standalone, delivery-aware runner for the ARM capacity campaign (#648, #636 C2). It spawns the server binary as a separate process (or connects to an external
  endpoint), drives deterministic scheduled relay traffic over real WebSocket clients on one monotonic clock, and writes versioned run artifacts — manifest with binary/config
  hashes and host identity, per-send/receipt event log, interval server resource samples, an HdrHistogram latency artifact, and an outcome summary that a replay of the raw events
  reproduces exactly. Missing, duplicate, misrouted, and out-of-order deliveries each invalidate with an explicit reason naming the first offending key; a send delay inside the
  generator bound stays a valid measurement and appears in the scheduled-send lag, while generator saturation, a slow reader (accounted by the server's slow-consumer counter), and
  server termination each invalidate with an explicit reason. Configure through `CAPACITY_RUNNER_*` variables; see `tests/capacity_runner/` and
  `docs/development/arm-capacity-audit.md`. The runner also measures the `latest` and `volatile` delivery classes: policy loss must arrive as exact server-stamped gap reports with
  a reason the class can produce, per-recipient latency tails ride the summary, and the pressure cells cross-check the server's per-class outcome counters against the validated gap
  coverage.
- Metrics: `websocket_shutdown_disconnects` counts every registered connection torn down with the server-initiated shutdown close (code 4000) (#727). The drain close fan-out and
  any close a drain superseded become observable on the Prometheus endpoint and the bounded `/metrics` snapshot without log scraping. A late WebSocket registration refused during a
  drain never registered, so it stays under `websocket_upgrades_rejected_draining`.
- Security configuration: optional per-encoding game-data payload ceilings, `security.max_game_data_bytes` (#634). Each encoding (`json`, `message_pack`, `rkyv`, `protobuf`) can
  carry its own payload cap, checked at admission before any budget charge or fan-out — exactly at the cap is relayed, over it is refused with `MESSAGE_TOO_LARGE`. Encodings
  without a configured cap keep the `max_message_size` frame cap, and an absent block keeps the default behavior byte-identical. Configured caps that the connection can negotiate
  are disclosed to v3 clients in `ProtocolInfo.game_data_limits` (canonical encoding order; absent on negotiated v2 connections and when nothing is configured). Validation rejects
  dead config: a zero cap, a cap above `max_message_size`, or a block with no caps.
- Reference clients: native and browser `--game-data-format
  <json|rkyv|protobuf>` (#627). The flag negotiates the encoding in
  `Authenticate`, validates it against the server's advertised
  `ProtocolInfo.game_data_formats` (an unadvertised encoding fails before
  any room is touched, naming the enabling server knob), sends
  `--relay-payload` bytes as raw binary frames under an opaque negotiation,
  and receives them through the strict v3 envelope — the delivery ledger and
  relay-receipt success criteria advance exactly as they do for JSON. Opaque
  modes are v3-only (v2 passthrough carries no sender attribution); the
  default `json` path is byte-identical. The browser client also accepts the
  `protobuf` token in its binary-envelope validator and emits opaque
  receipts (encoding token + base64 payload) with native parity.
- Protocol: opaque game-data encodings `rkyv` and `protobuf` are negotiable on v2 and v3 behind the new opt-in knobs `protocol.enable_rkyv_game_data` and
  `protocol.enable_protobuf_game_data` (#627). Default off: the default `ProtocolInfo.game_data_formats` advertisement stays byte-identical (`["json", "message_pack"]`). Enabled
  deployments advertise them after `message_pack` in canonical order; payloads relay as opaque bytes, the server never decodes them, and cross-format delivery reports
  `unsupported_format` instead of a JSON conversion. Existing per-sender and per-room byte budgets and the outbound size cap apply unchanged.
- Protocol: `ProtocolInfo.implementation_version` on negotiated v3 — the exact server release (for example `0.9.2`) disclosed behind authentication, so a client can pin the
  deployment it tested against. Absent on negotiated v2, whose wire shape stays byte-identical (#631). The startup log now also carries the version.
- Protocol: `JoinRoom.join_only` (optional, additive on v2 and the v3 correlated envelope). With `true`, a join naming an explicit `room_code` that does not resolve is refused
  `ROOM_NOT_FOUND` and never creates a room — collision-safe admission for directory-driven joins (#625). Absent or `false` keeps the legacy create-on-join contract; `true` without
  a `room_code` is refused `INVALID_INPUT`.
- Observability: WebSocket deadline cuts (`4001 auth_timeout`, `4004 idle_timeout`) now log the upgrade `request_id`, `received_frames`, and `elapsed_ms`, tying the cut to the
  accepted-upgrade correlation chain. A cut whose session never received a frame bumps the new `signal_fish_websocket_zero_frame_timeout_disconnects_total` Prometheus counter
  (#624): an accepted upgrade whose client data never arrived is provable from server output alone.

### Changed

- Native reference client: documents that a text `GameData` frame from a JSON-speaking room-mate is applied as-is under a negotiated opaque `--game-data-format` (#741). The
  server's text relay lane is format-blind by design; the behavior is unchanged.
- Security defaults: `security.max_connections_per_ip` now defaults to `64` instead of `24` (C1 config default coherence). Every seat of a fully occupied room registers from its
  source IP — players plus the auto-derived spectator capacity of 2× the player ceiling — so the old default equaled exactly one default roster (8 players + 16 spectators) with
  zero slack: the first reconnect or extra tab from behind one NAT was refused `IP_LIMIT_EXCEEDED`. 64 covers the documented 16-player NAT/LAN use case (16 players + 32 spectators
  = 48) with reconnect headroom; deployments that pin the knob explicitly are unchanged. The library-facing `ServerConfig::default()` derives from the same function instead of a
  divergent hardcoded value.
- Security: MessagePack game data nested deeper than 128 container levels now refuses on the JSON conversion path and on the token-bound binary envelope (#647, C1 parser
  boundaries). The conversion budget is an explicit wire contract enforced before any recursive decode, no longer rmp-serde's internal 1024-level guard: payloads nested 129-1023
  levels that previously converted now refuse as undeliverable with the existing exact report and advisory accounting. JSON already sat under serde_json's own 128-level limit, so
  both wire encodings are now symmetric; direct same-format relay is unchanged.
- Session defaults: `session.default_topology` now defaults to `mesh` instead of `relay` (#729). v3 rooms attempt the richest peer-to-peer rung their members negotiated (mesh
  WebRTC first, then host), and any member that cannot run peer-to-peer (v2 or relay-only) floors the room to relay. The relay floor itself never closes, so fallback data flow is
  unchanged. Pin `session.default_topology: "relay"` to keep the previous relay-first behavior.
- Observability: pending room creation now counts the room and creator at the atomic insert. Rollback, direct deletion, and abandoned-room repair count the creator leaving once,
  even when setup panics after insertion (#658).
- Relay: mixed-protocol rooms (v2 + v3 recipients) serialize relayed game data once per message instead of once per cohort (#636). The second cohort's JSON frame reuses the first
  cohort's exact `head + data` bytes and appends only its stamp suffix. Wire bytes are identical in every cohort; the relay allocation profile is unchanged or smaller, and the
  serialization hot loop spends one `data`-tree encode per relay instead of two.
- Reference clients: `--join-code` now sends `JoinRoom.join_only` on both the native and browser clients. A code that does not resolve is refused `ROOM_NOT_FOUND` as a visible
  protocol error instead of silently creating a room; `--create-room` keeps the legacy create-by-omission wire form (#630).
- Native reference client: webrtc-rs/rtc bumped to 0.21. The engine migrates to the `SettingEngineBuilder` API, and unknown future data-channel events log at debug instead of
  failing the build (#621).

### Fixed

- Configuration: a config source that is present but invalid now always fails startup instead of silently degrading in one of three ways (C1 config validation breadth,
  ARM-C038/ARM-C039/ARM-C040). A JSON source whose root is not an object — a truncated write leaving `null`, or a hand edit leaving an array or scalar — previously replaced the
  whole merged document in a mid-precedence file, silently reverting every lower-priority setting to compiled defaults while the process appeared healthy; it is now a hard error
  naming the source, at any precedence position. An unrecognized or non-string `logging.level` previously reverted silently to the default level; it now fails like every other
  invalid value (`warning`/`err` aliases and case tolerance unchanged). A configured config file that cannot be read — a dangling symlink or a symlink loop, both previously
  misreported as absent and silently skipped — now names the path and fails; only a genuinely missing file stays an optional, tolerated source.
- Configuration: a `SIGNAL_FISH__` environment override nested deeper than 16 `__`-separated levels now fails with a named error instead of overflowing the stack and aborting the
  process (ARM-C041); the deepest legitimate config path is 4 levels. Two case-variant overrides of the same knob (for example `SIGNAL_FISH__PORT` and `SIGNAL_FISH__port`) now fail
  naming both variables instead of resolving by unspecified environment iteration order behind a misleading warning (ARM-C042); canonical-vs-legacy alias pairs keep their
  documented canonical-wins resolution.
- Reconnection: a panic in the owned reconnect transaction's unwind supervisor no longer strands the reserved reconnect claim. The supervisor body previously ran outside the
  transaction's panic guard, so a panic in recovery itself escaped as a task failure while the claim snapshot still held the reservation — and claimed records are exempt from every
  expiry surface, so the player's reconnect would answer `AlreadyInProgress` until restart. The supervisor is now panic-guarded and its fallback resolves the record by the
  transaction's commit state: a delivered terminal response consumes the record (the one-time token stays spent), an uncommitted one is released for an immediate retry. Successful
  and ordinary panic recovery are unchanged (#738, ARM-C037).
- Reference clients: the native and browser reference clients now apply the server's JSON downgrade notice instead of aborting the handshake. The server refuses an unsupported
  requested `game_data_format` with an error frame before `Authenticated` and downgrades the session to JSON; both clients treated that frame as fatal, so an opaque request against
  a default deployment could not join at all. After the notice the clients run the JSON wire shape for every send and receive decision, emit a non-fatal notice event, and keep
  refusing repeat notices, other error codes, and authentication refusals. Both clients also refuse an opaque request when the server negotiates v2, matching their v3-only opaque
  wire shape (#627). Reference-client documentation now matches the shipped pins and the opaque runtime mode (ARM-C033, ARM-C034).
- Logging: the rejected-app-ID authentication warning no longer echoes the raw client-supplied ID. The ID is Debug-escaped, so control characters in a rejected app ID cannot forge
  operator-facing log lines. The rejection itself is unchanged: the connection still receives `INVALID_APP_ID` and closes.
- Logging: the server warning for game data that cannot be converted for a recipient now follows the existing one-notice-per-sender-per-second advisory cadence and includes the
  suppressed count. Previously every undelivered frame warned for every recipient, so one sender with an unsupported encoding could flood operator logs. The fail-closed
  missing-metadata error log gained the same encoding and reason fields the moved warning carried. Delivery reports, advisories, and drop counters are unchanged.
- Metrics: a shutdown-drain flip that cancels a parked reconnect-baseline reservation is now counted in `websocket_deliveries_canceled` instead of `websocket_messages_dropped`,
  matching the conditional-delivery park, and the two remaining silent releases of a reserved reconnect/join baseline — a failed baseline build and a drain-gated commit refusal —
  now resolve their counted delivery attempt as canceled too (#647). Queue capacity was always released; only the diagnostic attempt/outcome ledger was loose. Delivery behavior is
  unchanged.
- Metrics: reserved room-transaction and conditional-broadcast frames released by a panic between reservation and commit are now counted in `websocket_deliveries_canceled` (#725).
  A commit-hook, phase-callback, or broadcast replay-hook panic previously released every held reservation silently, while the same exits reached by an error or rejection each
  counted once. Delivery behavior is unchanged: no frame past the panic, recipient capacity released, and the room-event lane stays usable.
- Rate limits: a socket whose error-reply budget is exhausted now always receives its semantic `4006 inbound_rate_limited` close, even when a reconnect identity swap rekeys the
  connection during the exhaustion farewell (#697). The close pins the per-socket close signal instead of the map key. The authority kick's `4007 kicked` close follows the socket
  the same way, so a reconnect claim racing the eviction cannot lose the kicked close frame.
- Relay: an old socket's in-flight game-data frame can no longer charge a restored player's relay byte budgets before its stamp rejects delivery. Relay admission now holds the
  sender's source lifecycle gate through both budget waits and stamp/enqueue, and releases it before backpressured fan-out (#686).
- Prevent stale WebSocket Ping/Pong frames from keeping a restored player alive, and keep old error replies off the restored socket (#686).
- Admission: an old socket cannot join a room, join as a spectator, or retry reconnect under a restored player's identity (#686).
- Spectator leave: an old socket cannot send a leave failure to a restored player or detach a spectator role owned by another socket (#686).
- WebSocket dispatch: an old socket cannot release restored authority, change lobby readiness, start a game, store peer metadata, relay a WebRTC signal, publish transport status,
  or charge the restored socket's Ping reply budget after reconnect (#686).
- Moderation: an old socket cannot unban a player, transfer authority, change room access, or rotate the room code after the authority reconnects (#686).
- Moderation: an old socket's kick or ban cannot target peers after the authority reconnects on a new socket (#647).
- Relay: an old socket cannot send text or binary game data under a restored socket's player ID (#647).
- Reconnect: a leave request from a removed socket no longer removes the restored player's room seat (#647).
- Routing: a rejected stale terminal unroute preserves the player's newer room route or roomless response path (#647).
- Reconnect: a failed restore no longer leaves an unrouted player as room authority when membership cleanup also fails (#647).
- Moderation: concurrent kick and ban requests no longer deadlock when storage contains cross-room stale rows (#680).
- Moderation: a kick now follows a disconnected seat through a racing reconnect, so a second disconnect cannot leave a fresh token that restores the kicked player (#647).
- Database adapters now refuse protected room creation unless they can seal the room atomically. Server creation also refuses adapters without a pending room lifecycle, so
  unfinished rooms cannot become visible by default (#658).
- Refused room creations remain closed to players and spectators when setup and rollback storage writes both fail. The server retries deletion and releases the room code after
  storage recovers. A storage panic during creator setup also returns a failure and keeps the room repairable (#658).
- Interrupted room creation no longer holds a hidden room and its code until shutdown. Repair reclaims it after the creator stops, while active creators and unpublished rooms
  remain safe from room-expiry cleanup (#658).
- Peers no longer receive an old transport status after its sender leaves and rejoins a room (#647).

## [0.9.2] - 2026-09-21

### Changed

- The v2 wire samples (`.llm/code-samples/protocol/v2-client-messages.jsonl`, `v2-server-messages.jsonl`) are now concrete, complete frames. Every line deserializes into the real
  `ClientMessage`/`ServerMessage` enums and round-trips exactly, per the frozen v2 shapes in `tests/v2_wire_golden.rs`. The sample round-trip guard (`tests/protocol_samples.rs`)
  now covers the v2 files, so sample drift fails here instead of surfacing in client SDK codec corpora (issue #611).

### Fixed

- Reconnect no longer restores peer metadata from the old socket. A Direct host must send its current endpoint again before peers can use it (#647).
- Peer connection metadata from an old room seat can no longer overwrite the same player's new seat after a leave and rejoin (#647).
- Room creation now fails if the server cannot store its configured spectator limit. It removes the unpublished room so a retry can use the same code (#647).
- Room creation now fails and rolls back if the creator's requested name cannot be stored, instead of joining with the `Creator` placeholder (#647).
- Room creation now stops before `RoomJoined` if shutdown drain starts while the creator response is being built (#647).
- Reconnect rejects a saved player name already used by a seated player. The token remains valid for a retry while its window is open (#647).
- Reconnect now releases its token and rolls back a restored seat if shutdown drain starts before the response is queued (#647).
- Spectator joins now stop if shutdown drain starts while admission waits or while the join response is blocked (#647).
- Room-code rotation waits for an in-flight spectator admission before it drops the old code. It also skips its own code or a busy candidate instead of waiting on another code lock
  while holding the old one (#647).
- Spectator joins wait until room creation sets the configured spectator cap. A spectator can no longer enter a new room while its temporary unlimited value is visible (#647).
- Fortress WASM interop: the negative control's non-vacuity floor now scales with the callback budget the run actually drove (>= 90%) instead of an absolute 600 that sat exactly at
  the one-admission-per-callback cap's theoretical maximum — a fully working control completing 598/600 sends on a loaded runner read as vacuous (#639). The harness self-test pins
  the run-744 shapes and both acceptance boundaries.
- Devcontainer: every agent harness now launches the GitHub MCP server through the dotenv-aware `.devcontainer/github-mcp.sh` instead of the bare binary (`.vscode/mcp.json`,
  `.mcp.json`, `opencode.json`, and the Codex block). The launcher prefers the `GITHUB_MCP_PAT` / `GITHUB_PERSONAL_ACCESS_TOKEN` key in `.env.local` over the inherited environment
  and falls back to it, so a harness whose env var is empty no longer device-flows on every MCP call while a working key sits in `.env.local` (#496 family). Marker-owned Codex
  blocks migrate to the launcher idempotently; user-authored tables are untouched.
- The bus loopback fan-out now honors `SequencedMessage::excluded_players` (issue #581). A room-broadcast relay re-broadcast skipped the listed players, so a future cross-instance
  bus no longer echoes a relayed frame back to its original sender. Targeted bus messages keep explicit-target semantics; the empty list keeps today's plain broadcast. Only the
  in-memory coordinator dispatches bus messages, and nothing external constructs them yet, so no observable single-instance behavior changes.
- Protocol v2 server wire samples now cover every v2-visible `{type, data}` envelope server message: `AuthenticationError`, `RoomJoinFailed`, `RoomLeft`, `GameStarting`,
  `AuthorityChanged`, `Reconnected`, `ReconnectionFailed`, `PlayerReconnected`, the spectator join/leave family, and an `Error` frame with a start-game code (issue #611). Client
  SDK codec test corpora vendor these samples; the new lines follow the frozen v2 shapes in `docs/protocol.md` and `tests/v2_wire_golden.rs`.

## [0.9.1] - 2026-09-17

### Changed

- The two #550 stalled-lease pins (`stalled_app_cap_count_read_keeps_its_lease_alive`, `stalled_room_code_rotation_keeps_its_mutex_lease_alive`) now shrink their coordination-lock
  lease to 3 s. The knob is a test-only `coordination_lock_ttl_override_ms` on the server instance. Each pin runs in ~3.5 s instead of a real 10.4 s sleep. That real sleep
  red-waved the weekly mutation baseline (mutation run #221, issue #604). The 30 s mutants-profile slow-timeout override it forced is removed. A replacement guard pins the class:
  no `[[profile.mutants.overrides]]` relief while nothing needs it, and no `sleep(...)` under `src/` at or past the mutants profile's 10 s budget. Production lease TTLs, renewal
  behavior, and lock order are unchanged.
- Dependency hygiene: the direct `signature` dependency is gone. The `Signer`/`Verifier` traits now import through `ed25519-dalek`'s own re-exports, which are the exact trait
  versions the crate implements. A future direct `signature` major bump can no longer version-skew them (the Dependabot `signature` 3 bump broke every sign/verify call site).
  `rustls` moved to 0.23.45 (RUSTSEC-2026-0285). No wire, config, or behavioral change.
- Protocol v3 room snapshots no longer carry the server-internal `connected_at` join timestamp (issue #539, follow-up of #529). The write layer strips it from `RoomJoined`,
  `PlayerJoined`, `SpectatorJoined`, `Reconnected` (including nested replay events), the spectator fan-outs (`NewSpectatorJoined`, `SpectatorDisconnected`, `SpectatorLeft`), and
  the correlated `RoomOperationResult` envelopes, for players and spectators alike. Negotiated v2 connections keep the frozen legacy wire shape. The field was always
  server-internal diagnostics; no peer has a protocol use for another member's join time. Client SDK 0.13.0 parses the omitted field tolerantly; the in-repo Fortress fixtures now
  pin 0.13.0. Server storage, diagnostics, and the `GameStarting` handoff surface are unchanged.

  Deployment pairing: v3 clients built on client SDK 0.8.0-0.12.0 fail to
  parse these snapshots. Pair this server release with client SDK 0.13.0+
  for protocol v3. v2 clients are unaffected.

### Fixed

- CI: the `npm audit` retry steps now fail closed. The retry loop captured `status=$?` after a false `if` condition, which is always 0, so every finding — transient or genuine —
  exited the step green after three attempts (issue #601; visible in Dependency Audit run 34877650340). The transient-5xx retry with backoff is unchanged; a finding now fails the
  step. The loop's failure class had exactly two instances; both fixed, and a guard test now sweeps every workflow and the repo `scripts/**` shell scripts for exit-code captures
  directly after `fi` (the class), so a copy-paste reintroduction fails CI.
- Supply chain: the root npm graph resolves `smol-toml` 1.8.0 instead of the vulnerable 1.7.0 (GHSA-7w5x-hrqm-74c2, high, DoS via malformed TOML). `markdownlint-cli2` 0.23.3
  declares the patched `smol-toml` itself, so the temporary npm `override` is removed and `.markdownlint-version` moves to 0.23.3 in lockstep; a guard test pins the two versions
  together (issue #603).

## [0.9.0] - 2026-09-13

### Added

- Optional tenant-credential enforcement (issue #574): a deployment can now make the `connect_token` field mandatory server-side. The server-global knob
  `security.connect_token.required` (default `false`) refuses a token-less `Authenticate` with the new `CONNECT_TOKEN_REQUIRED` error code instead of falling back to
  public-`app_id` semantics; it reaches every mode, including open-policy mode where no allowlist registry exists. The per-tenant rollout uses `require_connect_token` on an
  `allowed_apps` entry (`true` enforces one app under a lax deployment, `false` exempts one app from an enforcing deployment; `None` inherits the global default). The refusal is
  retryable and budget-charged like every handshake refusal, and exhausting it closes `4006 inbound_rate_limited`. In open-policy mode the global knob also closes the legacy
  skip-`Authenticate` path: application frames before `Authenticate` are refused with `MISSING_APP_ID`, and a socket that never authenticates is closed with `4001 auth_timeout`, so
  released clients that skip the handshake stop working under enforcement. The posture installs and reloads on SIGHUP together with the verification key; a failed (corrupt-key)
  reload keeps the running posture. Startup validation (and the SIGHUP gate) rejects a `require_connect_token: true` entry with no verification key configured — dead config that
  could never admit. Documented in `docs/authentication.md`, the protocol reference, and the error-code reference.
- Optional tenant `connect_token` verification (issue #517): `Authenticate` gains one optional field, `connect_token`, minted and Ed25519-signed by the deployment's control plane
  and verified against a configured public key (`security.connect_token.public_key`, inline base64 or via `public_key_path`; the key is public material and reloads on SIGHUP with
  the allowlist). Verification runs after the app-ID allowlist resolves, in the ratified order: encoding, signature, expiry, a server-enforced maximum validity of 300 seconds plus
  a fixed 60-second clock-skew allowance, then byte equality with the presented `app_id`. Every failure reports the new `CONNECT_TOKEN_INVALID` error code on an
  `AuthenticationError` frame; the refusal is retryable on the same connection and charges the per-connection error-reply budget like every polite per-frame reply. Absent field
  keeps the exact public-`app_id` semantics, so released SDKs and self-hosted deployments are unaffected; a token presented to a server without a configured key is refused fail
  closed. The token is never logged or echoed. Token format, expiry rules, and the accepted within-window replay trade-off are documented in `docs/authentication.md`; the AsyncAPI
  `Authenticate` schema and the error-code reference list the new field and code.
- Admission lock lease renewal (issue #550): the room-cap critical sections (join lock and the per-app, per-game, and server-wide room-cap locks) now renew their distributed-lock
  lease every third of its TTL while held, so a slow or stalled storage call can no longer let the lease expire mid-hold and void the room-cap guarantee. A lease that is lost
  anyway (expired and taken over) is fail-visible: an error log plus the new `signal_fish_distributed_lock_renewal_failures_total` counter (also a
  `distributed_lock.renewal_failures` JSON snapshot field).
- HTTP/2 keep-alive on both serve stacks (issue #553): the plain and TLS paths arm a 20 s keep-alive PING interval with a 10 s acknowledgement deadline. hyper applies no
  header-read deadline to HTTP/2, so a direct-TCP client that completes the h2 preface and then parks is now closed instead of holding an fd, a task, and buffers forever. A client
  that answers PINGs still holds the connection; an h2-capable reverse proxy with its own idle timeout remains the stronger mitigation (documented in the deployment guide).
- Whole-response `/metrics` byte budget (issue #551): the JSON response is capped at 1 MiB. When the budget is exceeded, the oldest `dashboardCache.history` samples are dropped
  first (the newest survive) and the loss is marked with `dashboardCache.historyTruncated` and `historySamplesDropped`; a response still oversized without history is replaced by
  the same fail-visible truncation marker the metrics snapshot uses.
- Spectator fan-out slimming (issue #525, v3 only): the room-uniform `NewSpectatorJoined` and `SpectatorDisconnected` broadcasts no longer carry the full spectator roster to
  protocol-v3 connections. On v3 they are delta+count events — `current_spectators` is `[]` (the field stays present because released SDK parsers require it) and the new additive
  optional `spectator_count` field carries the room's total after the change. Members keep the roster current by applying these deltas to the roster from their `RoomJoined`,
  `SpectatorJoined`, or `Reconnected` snapshot, so per-join fan-out bytes drop from O(recipients × spectators) to O(recipients). Replayed copies (`Reconnected.missed_events`) are
  projected to the same v3 shape. Pre-v3 connections keep the exact frozen v2 bytes (full roster, no count field).
- Room access control and expanded moderation surface (issue #525, v3 only): four new `room_operation_ids` operations alongside the existing kick and rotation. `SetRoomAccess {
  password }` seals a room behind a join password (salted-hash storage, never logged or echoed; `null` reopens it) — sealed rooms refuse every seated or spectator join that does
  not present the password with the new `PASSWORD_REQUIRED` code, a missing and a mismatched password are indistinguishable, the check runs ahead of every other admission signal
  that could distinguish the room's state, and a password on the **creating** `JoinRoom` seals the room from birth: storage creates and seals the row under one insert, and an
  ambiguous commit that produced an unlocked row is refused rather than adopted. **Breaking (Rust API):** `GameDatabase` implementors overriding `create_room_classified` must
  accept the new trailing `join_password: Option<RoomPasswordCredential>` parameter; the trait contract is that the room becomes visible already sealed (the shipped in-memory
  implementation creates and seals under one guard set; the trait default now refuses protected creation). `BanPlayer` evicts a seated member exactly like a kick and additionally
  records the id on the room's in-memory ban list: while the room lives, the banned id cannot rejoin as a player or spectator (`BANNED`); `UnbanPlayer` lifts a ban idempotently.
  `TransferAuthority` hands the authority role to a seated member atomically (validated and granted under the room mutation gate, so the successor cannot depart between check and
  grant): every member receives the usual replay-recorded `AuthorityChanged` broadcast, and the sender loses every authority capability. New append-only error codes
  `PASSWORD_REQUIRED`, `BANNED`, and `TRANSFER_TARGET_NOT_FOUND`; optional additive `password` fields on `JoinRoom` / `JoinAsSpectator` (legacy top-level and correlated forms);
  success results `RoomAccessUpdated`, `PlayerBanned`, `PlayerUnbanned`, `AuthorityTransferred`; new counters `room_bans` / `room_unbans` and the now-live `authority_transfers` /
  `authority_transfer_conflicts` (JSON snapshot fields, like the existing moderation counters).
- Loud reconnection-token credential documentation (issue #523): the [Reconnection security notes](docs/concepts/reconnection.md) now state the bearer-credential property up front
  — possession authorizes seat takeover within the window — with operator guidance to shrink `reconnection_window` and to require the mTLS fingerprint second factor
  (`security.transport.token_binding.require_client_fingerprint`) in hosted deployments, plus a "Reconnection token exposure bounded" section in the pre-deployment checklist.
- Authority moderation surface (issue #525, v3 only): two new `room_operation_ids` operations. `KickPlayer` lets the room's authority remove a seated player: the seat is removed
  with the ordinary departure machinery (replay-recorded `PlayerLeft` roster delta, reconnection token discarded), the kicked connection receives a best-effort `KICKED` error frame
  and closes with new private close code `4007 kicked`, and reconnection is never armed for a kicked seat. `RegenerateRoomCode` lets the authority rotate the room code: existing
  members and reconnection tokens are unaffected, the old code stops resolving immediately, and the success result carries the fresh code. Refusals use the new `NOT_ROOM_AUTHORITY`
  and `KICK_TARGET_NOT_FOUND` error codes.
- Default spectator capacity (issue #525): `server.default_max_spectators` (`null` by default) derives each created room's capacity from its player ceiling (`2 * max_players`); a
  positive value fixes the cap for every created room; `0` restores unlimited spectators. This makes `TOO_MANY_SPECTATORS` reachable on defaults instead of having unbounded
  spectator fan-out.
- Rate-limit rejection forensics (issue #526): each limiter now tallies budget rejections per player (and relay-ceiling rejections per room) over its existing fixed window. The
  first rejection of a window logs an info line naming the player or room and the budget; the next enforcement call after the window rolls over logs a per-budget summary. Log
  volume stays bounded regardless of rejection volume (one first-rejection line per exceeded budget plus one summary per window). `PlayerRateStats` now reports the current window's
  per-budget rejection counts via `RoomRateLimiter::get_player_stats`.
- `SIGHUP` reload of `security.allowed_apps` (issue #522): the server re-reads its configuration (including the `security.app_auth_path` registry file), validates the new set with
  the startup rules, and swaps it atomically — new handshakes resolve against the new set, in-flight handshakes keep the one they resolved. A set that fails to load or validate
  keeps the running allowlist and logs the error. Removing an application stops new handshakes for that label immediately; live connections keep their resolved context. Only the
  allowlist is applied live; every other field still requires a restart. POSIX platforms only (no effect on Windows).
- `server.max_rooms` (default 10000): server-wide ceiling on total live rooms across every game name, enforced atomically under a server-global cap lock. Denials reuse the
  `MAX_ROOMS_PER_GAME_EXCEEDED` wire code. **Breaking (Rust API):** `Database` implementors must now override the new fail-closed `get_total_room_count` query for room creation to
  work.
- `rate_limit.max_inbound_error_replies` (default 3000 per window): per-connection budget on polite error replies (malformed, oversized, or wrong-state inbound frames), closing
  budget-exhausted connections with the new close code `4006 inbound_rate_limited` after a best-effort `RATE_LIMIT_EXCEEDED` error frame. Admitted traffic is untouched — every
  message kind keeps its own budget — so honest high-throughput clients are never gated; rejections export as `signal_fish_rate_limit_inbound_error_reply_rejections_total`.
- `websocket.http_header_read_timeout_secs` (default 10): pre-upgrade HTTP header-read deadline, now armed explicitly on both the plain and TLS serve paths (hyper's 30s default was
  silently inert without an explicit timer).
- Devcontainer agent tooling now keeps Codex, OpenCode, Nanocoder, and the Z.AI Vision MCP server current on create and launch without blocking editor attachment; configures GitHub
  plus Z.AI Vision, Web Search, Web Reader, and Zread MCP servers for Codex, Claude Code, Copilot/VS Code, OpenCode, and Nanocoder, loading `.env.local` at Z.AI MCP startup so
  credential updates take effect after restarting MCP servers; and verifies that user-owned global npm installs work without `sudo` across fresh clones and full rebuilds.
- `security.allowed_apps[].max_relay_bytes` (optional per-app override of `rate_limit.max_relay_bytes`): allowlisted deployments can replace the server-wide per-sender relay byte
  budget per tenant, so hosted tiers can bill and alarm independently (raise for a paid tier, lower for a trial tier) without moving the global default (issue #530). The override
  changes only the budget value — the fixed window stays anchored to the sender, so rotating app labels cannot reset or fork a window — and must be `> 0` when set (startup
  validation rejects zero). Open-mode deployments never carry an override: their application identity is a client-chosen label. Configured via the
  `SIGNAL_FISH__SECURITY__ALLOWED_APPS` JSON and the external app-registry file.
- Per-application relay egress attribution: admitted relay payload bytes are attributed per authenticated application — cumulative `signal_fish_relay_app_bytes_total{app_id}`
  Prometheus series and the snapshot field `players.app_relay_bytes` (sorted map) — so hosted tiers can bill and alarm per tenant (issue #530). Only allowlisted applications are
  attributed (the map is bounded by the configured allowlist); open-mode application IDs are client-chosen labels and are never attributed.
- Reliable-class slow-consumer eviction attribution (issue #530): the sender of the reliable-class frame whose enqueue timed out past the slow-consumer deadline — and which
  initiated the recipient's close — is now attributed in the new cumulative `signal_fish_websocket_slow_consumer_eviction_attributions_total{sender}` Prometheus series and the
  snapshot field `connections.slow_consumer_eviction_attributions`, and the eviction warning log carries the triggering sender. A member streaming maximal reliable frames could
  previously evict room-mates with `SLOW_CONSUMER` while the flooding sender was never identifiable. The ledger's lifetime is the sender's connection registration (the
  `connection_delivery_stats` pattern): it follows the sender across a reconnection identity swap and dies at disconnect, so a departed sender can never resurrect a stale series
  and the map is bounded by live connections. Latest/volatile frames (which supersede or bypass backpressure) are never attributed.
- `rate_limit.max_room_relay_bytes` (default `1073741824`, 1 GiB per window): per-room aggregate game-data relay byte ceiling charged on every accepted relay, in addition to the
  per-sender budget (issue #530). The per-sender budget bounds one sender; many individually under-budget senders in one room could still multiply egress without bound. A frame
  that exhausts the room's window is answered with `RATE_LIMIT_EXCEEDED` and is not relayed; the charge is all-or-nothing and overflow-safe, and the sender's budget is charged
  first so a frame its own sender cannot afford never drains its room's ceiling. Accounting: the new `signal_fish_rate_limit_relay_room_bandwidth_rejections_total` Prometheus
  counter (snapshot field `rate_limiting.relay_room_bandwidth_rejections`, included in the rejection total). A room-ceiling rejection retains the sender-budget charge the frame
  already committed (the submit happened), so a sender backing off after room rejections also sees its own window headroom shrink. Room windows are swept by the existing
  rate-limiter cleanup task, so deleted rooms cannot leak entries. A zero ceiling remains an explicit library-only total-rejection policy; the binary config path rejects it.
  Configurable via `SIGNAL_FISH__RATE_LIMIT__MAX_ROOM_RELAY_BYTES`. Public Rust API (breaking): `rate_limit::RateLimitError` gained the `RoomRelayLimitExceeded` variant and
  `metrics::RateLimitingMetrics` gained the `relay_room_bandwidth_rejections` field; exhaustive matches and exhaustive struct literals downstream must handle them.
- `security.max_connection_info_bytes` (default `8192`): per-entry size cap on self-declared peer metadata (`ProvideConnectionInfo`), measured as canonical JSON — the same bytes
  that are broadcast. An oversized entry is answered with `MESSAGE_TOO_LARGE` and not stored. The entry is stored verbatim and broadcast to every room member in
  `GameStarting.peer_connections` and room snapshots, so an unbounded entry shared across a full roster could push those aggregates past the outbound message cap and close every
  recipient with `1009 outbound_message_too_large` — a one-shot peer-eviction primitive (issue #524). Startup validation also rejects the dead shape (cap above `max_message_size`)
  and the roster-busting shape (its product with `protocol.max_players_limit` above `security.max_outbound_message_size`). Configurable via
  `SIGNAL_FISH__SECURITY__MAX_CONNECTION_INFO_BYTES`.
- `rate_limit.max_relay_bytes` (default `268435456`, 256 MiB per window): per-sender game-data relay byte budget charged on the sender-controlled payload (binary payload length;
  canonical JSON length for the text lane). The relayed game-data path previously had no sender-side limit or accounting, so one player could stream 64 KiB frames to a full roster
  at line rate on the operator's egress bill (issue #519). An over-budget frame is answered with `RATE_LIMIT_EXCEEDED` and is not relayed; the charge is all-or-nothing and
  overflow-safe. Accounting: per-sender relayed bytes in player rate stats, the new server-wide `signal_fish_relay_bytes_total` Prometheus counter (snapshot field
  `players.relay_bytes_total`), and the new `signal_fish_rate_limit_relay_bandwidth_rejections_total` rejection family (`rate_limiting.relay_bandwidth_rejections`). A zero budget
  remains an explicit library-only total-rejection policy; the binary config path rejects it. Configurable via `SIGNAL_FISH__RATE_LIMIT__MAX_RELAY_BYTES`.
- WebSocket upgrade outcomes distinguish server faults from client faults: a refused negotiation whose HTTP response is a 5xx now lands in the new `rejected_server_fault` outcome
  lane (response header `x-signal-fish-upgrade-outcome: rejected_server_fault`, snapshot field `rejected_server_fault`, Prometheus outcome label) instead of the client-fault
  `rejected_token_binding_negotiation` lane, so a server-side regression cannot inflate the client-attack signal that shapes per-peer rejection windows. Accepted upgrades whose
  socket handover fails after the 101 response now log a warning with the request ID and count the new `signal_fish_websocket_upgrades_failed_after_accept_total` counter (snapshot
  field `failed_after_accept`, excluded from the attempts conservation sum) instead of being unobservable (issue #396).
- `security.max_connections` (default `10000`): a server-wide concurrent-connection ceiling refusing registration with the new `RegisterClientError::CapacityExceeded` and the same
  `TOO_MANY_CONNECTIONS` wire error as the per-IP cap. The per-IP cap bounds one source, but total ownership was that cap multiplied by the number of distinct source IPs; the
  ceiling bounds the whole server regardless of source spread (issue #502). Startup validation rejects a zero ceiling and a per-IP cap above the ceiling (dead config the ceiling
  would always preempt).
- `security.app_auth_path` (default unset): path to an external app-registry file of the shape `{"apps": [...]}` whose entries use exactly the `allowed_apps` shape. The file's
  entries are appended to the allowlist at config load time — before enforcement, `--validate-config`, and `--print-config` — so a control plane can own the live registry in a
  read-only-mounted file (the intended contract for the cloud deployment's `/etc/signal-fish/app-auth.json`) while the main config keeps static bootstrap apps (issue #516).
  Admission is fail-closed: a missing, unreadable, malformed, or contract-violating file is a startup error naming the file; unknown entry keys and `app_secret` are rejected
  outright; duplicate `app_id` values across the two lists fail startup validation with the indexed `allowed_apps[N].app_id` error. Configurable via
  `SIGNAL_FISH__SECURITY__APP_AUTH_PATH`.
- Readiness probe endpoints `/readyz` (top level) and `/v2/readyz` (nested router): 200 until the shutdown drain begins, then 503. `/health` stays liveness-only and keeps answering
  200 through the drain, so orchestrators can now distinguish "draining: stop routing new connections" from "dead" and remove an instance from rotation while its clients still
  receive the graceful `GoingAway`/`4000` closes (issue #521).
- Startup now reports the effective security posture: an info line with the app-ID allowlist mode, registered app count, and metrics-auth mode, plus a warn line per disabled gate
  (allowlist enforcement off, metrics auth off) so a fail-open deployment is visible in `docker logs` instead of silent (issue #515). `--validate-config` gained `App-ID allowlist
  enforced` and `Registered applications` summary lines.
- TURN over TLS and coturn monitoring in the documented deployment (PLAN P8): the compose `turn` profile gains an opt-in TLS listener (`turns:`, port 5349, DTLS included) via
  `TURN_TLS_CERT`/`TURN_TLS_PKEY` host paths, with a fail-fast guard for a half-configured pair or a mounted PEM that is empty, non-PEM, or unreadable by the coturn user (uid
  65534), and always-on Prometheus metrics published on host loopback port 9641. `docs/deployment-turn.md` gains "TURN over TLS (turns:)" and "Monitoring" sections with the setup
  steps, live series names, and scrape paths.

### Changed

- Relay egress delivery semantics are now pinned by tests (issue #396): on a protocol-v3 connection a queued control message precedes a staged data batch, and teardown abandonment
  accounting covers both the socket batcher and the queue per delivery class. No behavior change; the pins fail if a refactor flattens the writer's control bypass or drops the
  batcher from the abandonment ledger.
- Close-code attribution under racing close conditions is now documented and pinned: the first condition pinned wins the close code (only `4000 server_shutdown` supersedes an
  earlier reason). A `4006` error-reply budget exhaustion that races a `4007` kick, for example, still spends the budget and counts its rejection, but the close frame keeps `4007`.
  The recipient-side undeliverable-format advisory is also spelled out as never charged against the `4006` budget (issue #396).
- The inbound error-reply budget now charges every polite per-frame reply (issue #518). Before, only inbound messages counted, so a client could flood requests and receive
  unlimited free replies. The charged replies are: `Error` refusals (including retryable `AuthenticationError` handshake refusals and the unsupported-`game_data_format` warning),
  `RoomJoinFailed`, `SpectatorJoinFailed`, and `ReconnectionFailed` refusals, `AuthorityResponse` denials and internal-error replies, room-operation and moderation failure
  envelopes, and the `Pong` answering an application `Ping`. Relay traffic, broadcasts, and unsolicited server events never charge. When the per-window budget
  (`rate_limit.max_inbound_error_replies`, default 3000) is spent, the server sends a farewell, closes with `4006 inbound_rate_limited`, and counts one rejection. The budget
  follows the physical socket across a reconnect identity swap.
- The nightly `cargo-udeps` compile moved to a daily 07:00 UTC cohort (issue #512). Its result is informational (`continue-on-error`), so it no longer reruns on every covered pull
  request. `cargo-machete` stays on every pull request as the fast gating signal. This reverses the workflow's earlier no-schedule stance; the guard tests pin the new contract. The
  dead `examples/**` path filter is gone; no such directory exists.
- The `deny` supply-chain job no longer saves or restores a Rust dependency cache (issue #512). Every analyzer there is a prebuilt binary, and `cargo sbom` shells out to `cargo
  metadata` only. Nothing consumed the cache.
- The `lint` job no longer re-runs `cargo fmt --all -- --check` (issue #512). The `quick-check` gate owns formatting on every event, and rustfmt output is platform-independent, so
  the macOS and Windows cron legs gained nothing from the re-check.
- Seven workflows carry corrected "Runs on" headers after the issue #557 push-wave removal. Their triggers are unchanged.
- Post-rotation authority transfer code visibility is now stated as the documented contract (issue #566): `RoomCodeRegenerated` goes only to the acting authority,
  `AuthorityChanged` carries no room code, and no message queries the current code. A member who receives the authority role after a rotation therefore knows only their join-time
  code. Share the new code with the successor out of band before or with the transfer. The authority and rooms-and-lobbies concept guides, the protocol reference, and the AsyncAPI
  descriptions state the contract; a unit test pins it.
- Stale-code join-or-create semantics are now stated as the consumer contract (issue #561): a code rotated away by `RegenerateRoomCode` is an unknown code, and a join that names it
  afterwards opens a fresh, unrelated room under it. Clients must treat any `RoomJoined` for a code the user did not just create as a new room, never as a return to the previous
  one; after a rotation, share only the new code. The rooms-and-lobbies and authority concept guides state the contract.
- Documentation Validation no longer triggers on push to main (issue #512): the post-merge push wave is reserved for deployment side effects, per the issue #557 doctrine.
  Pull-request coverage is unchanged. The release preflight proves the workflow on a release commit through the merged release pull request's own `pull_request` run (identical
  squash content) instead of an exact push run.
- Two pull-request path filters no longer allocate workflows whose suites do not consume the change (issue #512): Verification Nightly no longer fires on the sequenced-relay trace
  inputs (its only consumer of them is the schedule-only trace-validation job; Formal Verification owns the per-PR gating), and Browser Interop now triggers on `clients/browser/**`
  and `clients/native/**` instead of all of `clients/**` (the fortress fixture packages are not suite inputs).
- Allowlist reloads prune the `app_relay_bytes` series of revoked app IDs (issue #552): departed tenants no longer surface forever in the `/metrics` JSON snapshot and
  `signal_fish_relay_app_bytes_total`. A still- connected client whose app was revoked may re-create its series by relaying; re-adding a revoked app ID starts from no series until
  new traffic arrives.
- Mid-game `TransferAuthority` semantics are now documented and pinned (issue #554): the transfer moves the moderation and start-game role only. The finalize-time transport host of
  a running session does not move; departure-driven host failover remains the only re-plan path. See "The Role and the Transport Host Are Not the Same Thing" in [Authority
  System](docs/concepts/authority.md).
- **Windows CI lanes moved to the daily cron, issue #512:** the `Lint` and `Nextest` windows legs no longer run on every push and pull request; they join the macOS legs in the noon
  UTC daily cohort against `main`. Windows bills at 2x Linux per minute and the server deploys on Linux containers, so per-event Windows signal bought little: measured over the
  seven most recent successful CI runs, the Windows pair averaged ~40 billed minutes of the ~92 billed minutes per run (43%). Per-event CI billing drops by that share; the daily
  cron gains one Windows lint/nextest pair, which one CI-triggering event per day pays back (the repository averages several). Cross-OS regressions now surface next-day instead of
  pre-merge, matching the issue #513 macOS trade. The `CI / Lint (windows-latest)` and `CI / Nextest (windows-latest)` check names are unchanged and keep being produced by the
  cron.
- **Miri and AddressSanitizer moved to the daily cron, issue #512:** the two Miri lanes and the ASan lane no longer run on every push and pull request; `Advanced Safety` now runs
  on a daily 02:00 UTC schedule against `main` (plus manual dispatch). Both analyzers re-execute the library suite the per-event nextest lane already runs, at 10–50x
  interpreter/instrumentation cost: measured hosted, the Miri pair plus ASan average ~38 Linux-billed minutes per eligible change. The cron runs the identical commands, so a
  memory-safety regression surfaces next-day — the same accepted trade as the macOS/Windows lint/nextest cohort (issue #513) and the instrumented coverage gate. Neither lane is a
  branch-protection required check, so no per-PR check waits on these names.
- **Native-client Windows/macOS interop moved to the daily cron, issue #512:** the `Native Client Build + Live WebRTC (windows-latest)` and `(macos-latest)` lanes no longer run on
  every push and pull request; they run on a daily 05:00 UTC cohort against `main` (plus manual dispatch). macOS bills at 10x and Windows at 2x Linux per minute: measured hosted,
  the pair costs ~28 billed minutes per triggering run. The Linux `Native Client Interop` lane keeps running the full eight-scenario suite on every event, including the exact
  two-peer live cell the moved lanes run. The check names are unchanged and keep being produced by the cron.
- **Stray join passwords now fail closed, issue #546:** a `JoinRoom` or `JoinAsSpectator` request that presents a password to an open (unsealed) room is refused with
  `PASSWORD_REQUIRED` instead of being silently seated. A password-carrying join states the intent to enter a sealed room; when the code already exists as an open room, the room
  under that code was created by someone else (the room-namespace squat), and seating the joiner would place them — their identity, connection info, and signaling traffic — under
  that room's authority. The refusal is indistinguishable from a sealed-room mismatch, so the outcome leaks nothing about the room's policy. Password-less joins to open rooms,
  creation-time sealing, and reconnection tokens are unchanged. The whole join-password surface is unreleased (it shipped after v0.8.0), so no released SDK observes a behavior
  change.
- **Protocol v3 snapshot trim, issue #529:** room snapshots sent to protocol-v3 recipients no longer echo `PlayerInfo.connection_info`. The self-declared metadata (including
  credential-looking `relay.token` values and arbitrary `Custom` JSON) keeps its single consumer, the `GameStarting` legacy handoff surface (`PeerConnectionInfo`, both versions).
  Frozen v2 snapshots are byte-identical and keep the field. `connected_at` stays on the wire for BOTH versions: every released client SDK (signal-fish-client 0.8.0 through 0.12.0)
  deserializes it as a required field, so trimming it needs a coordinated SDK change. The AsyncAPI spec's `V3PlayerInfo` drops `connection_info`. The write layer projects nested
  `Reconnected.missed_events` copies and correlated `RoomOperationResult` envelopes per recipient cohort.
- `logging.enable_file_logging` now defaults to `false` (issue #526): stdout is the single log sink, and rolling files have no size cap, so the default container configuration
  wrote into the writable layer without bound between stdout shipments. Deployments that want rolling files set the flag (and `logging.dir`) explicitly and manage retention
  themselves.
- Open-policy application UUIDs are now derived under an open-policy-only namespace (issue #518). Previously a well-formed UUID sent as `app_id` became the application UUID
  verbatim. A client could therefore forge any application's identity in per-app metrics and attribution, including a configured application's derived UUID. The derivation stays
  deterministic in the label: the same label keeps the same UUID, and room-membership behavior is unchanged. Only the resulting UUID values differ.
- The `/metrics` response is now bounded against traffic-sized growth (issue #518). Guards: the `metricsSnapshot` field is capped at 128 KiB of serialized JSON and replaced by a
  `truncated`/`sizeBytes`/`capBytes` marker when larger. The `roomsByGame` and `gamePercentiles` maps are capped at 256 entries each (lexicographically first names kept), in the
  current view and in every `dashboardCache.history` sample, with a `<field>Truncated: true` marker when entries are dropped. Truncation warnings are throttled. These maps and the
  snapshot's per-identity maps grow with live traffic and client-chosen names, so a metrics endpoint without auth was a disclosure and response-size risk.
- CI cost cohort (issue #513): the macOS `Lint`/`Nextest` lanes moved from every push/pull request to the daily noon cron against `main` (macOS bills at 10x Linux per minute while
  deployments are Linux containers), so macOS regression signal is next-day instead of pre-merge. The `quick-check` fail-fast gate now runs on every event including the schedule;
  the `CI / Lint (macos-latest)` and `CI / Nextest (macos-latest)` check names keep existing via the cron. The audit lane's `npm audit` steps now retry transient registry 5xx
  responses with bounded backoff instead of failing the lane on an otherwise-green tree.
- Public Rust API (breaking): `RoomRateLimiter::check_relay_bytes` gained an `app: Option<rate_limit::AppRelayPolicy>` parameter carrying the sender's resolved allowlist policy
  (issue #530); passing `None` preserves the previous server-wide-budget behavior exactly. The new public `rate_limit::AppRelayPolicy { app_id, max_relay_bytes }` and
  `auth::AppContext.max_relay_bytes` are part of this change; exhaustive call sites and struct literals downstream must adapt.
- Room admission is now application-scoped in both security modes (issue #520): a created room is stamped with its creator's application identity (the `Authenticate` handshake app
  ID), and an owned room admits only same-application members — seated joins, spectators, and reconnects alike, with the same non-enumerating `ROOM_NOT_FOUND` denial the allowlist
  mode already returned. Previously the room namespace was shared by `(game_name, room_code)` alone: in open deployments the first authenticated app to touch a room adopted it, and
  any client could claim or join any room across applications. Migration: rooms created before this change (and rooms created by connections that never completed the optional
  open-policy `Authenticate`) stay unowned until the first identified seated member joins, whose application then claims the room; context-less connections keep the legacy behavior
  among themselves but can no longer enter an owned room. Open-policy application identity remains a client-chosen, spoofable label, so this boundary is a soft tenancy bound;
  deployment-grade guarantees still require allowlist enforcement. **Behavioral:** clients that share a `game_name` but present different app IDs no longer see each other's rooms.
- Configuration admission for the `security` subtree is now strict: unknown keys in `security`, `security.transport`, `security.transport.tls`, `security.transport.token_binding`,
  and `security.allowed_apps` entries are a startup error instead of being silently ignored (issue #510). A typo'd security knob — e.g. `tls.enable` instead of `tls.enabled` —
  previously started the server with that knob's default (potentially plaintext while the operator believed TLS was on); it is now rejected with the unknown field named.
  `SIGNAL_FISH__SECURITY__*` environment overrides travel the same merged document and are rejected the same way. Deprecated aliases (`require_websocket_auth`, `authorized_apps`)
  and the loader's legacy-key normalization are unaffected; non-security sections keep the tolerant parse. **Breaking (Rust API):** library embedders who deserialize
  `Config`/`SecurityConfig` directly with serde (bypassing the loader's normalization) now get an unknown-field error for stray keys inside the security subtree (including
  `transport`, `tls`, `token_binding`, and `allowed_apps` entries) instead of silent tolerance; stray keys elsewhere keep the tolerant parse.
- Config admission no longer silently rewrites contradictory policy (issue #396): `logging.rotation` values other than the documented `daily`/`hourly`/`never` (case-insensitive)
  are rejected at startup instead of silently falling back to daily rotation, and `metrics.dashboard_cache_ttl_secs` below `metrics.dashboard_cache_refresh_interval_secs` is
  rejected instead of being silently raised to the refresh interval (inverting the operator's freshness policy). A dashboard history window wider than the bounded 720-sample
  capacity now warns at startup (it always kept only the most recent samples). Session config silently-dead combinations — `enable_ice_pregather` without `enable_webrtc`, a static
  `turn:`/`turns:` entry without both a username and a credential, and `game_topology_mappings` keys differing only by case (at most one can ever match; lookups are case-sensitive)
  — now warn at startup.
- Auth rate limiting for allowlist entries with an explicit `rate_limit_per_minute` now enforces two sliding windows: the application-wide ceiling and a per-source (IP) share of
  half that budget (at least one). A single source can no longer continuously exhaust an application's handshake budget and lock out legitimate handshakes; rejected handshakes
  consume no budget in either window (issue #502). Public Rust API (breaking): `auth::AppIdAllowlist::resolve_app_id` now takes the connection's source `IpAddr`, and
  `server::RegisterClientError` gained the `CapacityExceeded` variant.
- `security::CLIENT_FINGERPRINT_HEADER_CANDIDATES` no longer lists `x-amzn-mtls-clientcert`: that AWS header carries the URL-encoded client certificate PEM, not a SHA-256
  fingerprint, so an embedder mapping it into a `ClientCertificateFingerprint` would bind identity (and any derived proofs) to a meaningless string. Embedders that terminate
  AWS-native mTLS must hash the decoded certificate themselves (issue #396).
- **MSRV and coverage suite lanes moved to the daily cron, issue #512:** each push or pull request previously executed the full test suite three times on ubuntu — `nextest` (~10
  min), the instrumented `llvm-cov` coverage run (~12 min), and the MSRV full `cargo test` run (~12 min). The suite's pass/fail signal is already covered per-event by ubuntu
  `nextest`, so the instrumented coverage gate and the MSRV full-suite run now join the noon UTC daily cohort against `main` (next-day signal, matching the macOS/Windows lanes from
  issue #513). The MSRV job still runs on every event: it verifies MSRV compilation of all targets and features with `cargo check`, which is the actual MSRV-breakage class.
  Measured from recent successful CI runs, per-event CI billing drops by roughly 20 Linux minutes per CI-workflow event (about 13 events/day); the daily cron gains two parallel
  ubuntu lanes, which one CI-triggering event per day pays back.

### Fixed

- Below-minimum protocol negotiation is retryable in enforced open-policy mode (issue #396 seam sweep). A socket in open-policy mode with tenant credential enforcement armed starts
  handshake-incomplete (issue #574), so an explicit `Authenticate` whose `protocol_version` falls below `protocol.min_protocol_version` is now a retryable refusal — the same
  contract as allowlist mode — instead of closing the socket like the legacy open-mode path does for contradicting a provisionally completed endpoint default. The pre-upgrade
  endpoint floor check now also applies only while enforcement is disarmed: an enforcing socket's endpoint default never governs, so it survives connect and the explicit
  `Authenticate` decides. Legacy open-mode behavior (refuse-and-close) is unchanged and pinned.
- The release preflight no longer blocks every release (issue #512 follow-up to the issue #557 CI consolidation). `scripts/check-release-preflight.sh` required a completed
  successful `push` run of the workflow named "CI" at the exact release commit, but issue #557 removed the push triggers from every validation workflow, so the requirement became
  unsatisfiable and the next release would have failed closed. The preflight now also accepts the merged release pull request's own completed successful `pull_request` run at the
  head that squash-produced the release commit: identical content, proven per event. The exact push run remains accepted first; resolution of the release commit to its pull request
  is strict and fails closed on a missing, ambiguous, malformed, or failed mapping. A behavior-matrix test pins both legs and every failure mode.
- A fresh join into the same room no longer leaves the dropped membership's pending reconnection record behind (issue #396 cross-feature seam sweep). The record previously survived
  the seat commit, so the next disconnect merged the stale record — keeping its token, deadline, and epoch/sequence view — and destroyed the token the join had just issued: the
  client's only live credential then failed with a misleading `TokenMismatch`, and a holder of the older token could restore a superseded membership. A join now discards the
  unclaimed same-room record (the same "a join is a new membership" rule the readiness state already followed). Claimed records (an in-flight token restore) and records for other
  rooms are untouched. A red-first regression test pins the invariant.
- A same-room spectator join now also discards the player's unclaimed pending reconnection record (issue #396, same seam class). The record previously survived the spectator
  admission, so after the spectator session ended a `Reconnect` with the pre-spectator token re-seated the player — a superseded membership resurrected through a stale credential,
  and a violation of the "rotates on every join" contract, which spectator joins now explicitly document. A red-first regression test pins the invariant.
- The seal-restore admission contract is now pinned (issue #396 seam adjudication): `SetRoomAccess` seals fresh admissions only. A pending reconnection record armed before the seal
  still restores its holder into the sealed room with no password — `Reconnect` carries no password field, and resuming a prior membership through a live bearer seat credential is
  not a fresh admission; a ban is the tool that refuses restores. A pin test and the `SetRoomAccess` documentation (authority, rooms-and-lobbies, reconnection concepts) state the
  contract.
- The moderation target surface is now pinned (issue #396 seam sweep): `KickPlayer` and `BanPlayer` evict a seated member or a pending-record holder only. A live spectator of the
  same room is neither, so both operations refuse with `KICK_TARGET_NOT_FOUND` and leave the spectator session, the roster, and the ban list untouched. A data-driven pin test
  states the contract for both operations.
- The `TOO_MANY_SPECTATORS` admission refusal is now pinned at the service level (issue #396): a room at its configured spectator cap refuses the next admission without publishing
  a role or mutating the roster, and a departure frees exactly one admittable seat.
- The stale-code rotation contract from the preceding Changed entry is now pinned end-to-end (issue #561 resolution): a spectator join with a rotated-away code is refused
  `ROOM_NOT_FOUND`, and a seated join opens a fresh, unrelated room under it with first-claim authority while the rotated room stays intact under its new code.
- A moderation eviction of a pending-record holder no longer closes the holder's live spectator session in another room (issue #396, same class as the residue-only eviction rule).
  The route read that gates the farewell and the `4007 kicked` close saw only seated routes, so a record holder spectating a different room lost that unrelated session to an
  authority it never joined. The spectator role is now checked alongside the seated route: the holder keeps the session, the record is still tombstoned, and a ban still records the
  ban bit. A red-first regression test pins the invariant for kick and ban.
- `TransferAuthority` no longer grants the role onto a stale residue row (issue #396, same class as the kick path's rerouted-target handling). A storage-failed detach can leave a
  durable row behind while the player is routed — or seated — in another room. The grant previously validated only the durable row, announced `AuthorityChanged` for a target that
  could never act for the room, wedged every authority operation behind `NotRoomAuthority`, and later cleared the role silently when the residue was repaired — a stale view no
  event would ever correct. The transfer now requires the target's live route to be this room and otherwise refuses with the same `TransferTargetNotFound` classification as a
  non-member. A red-first regression test pins the invariant.
- Deleting a ghost spectator row during the maintenance sweep now publishes the absolute correcting `SpectatorDisconnected` event (issue #396). A failed compensating rollback keeps
  the row visible, and a racing admission announces it through its baseline or delta; the sweep previously deleted the row silently, so live members kept the ghost in their count
  until the room's next spectator event — indefinitely for a quiet room. A storage fault while reading the room for the correction re-queues the repair for the next sweep instead
  of dropping the notification; the re-queued notification marker is distinct from the rollback marker, so a later successful rollback for the same identity cannot suppress it.
  Members that never saw the ghost apply the identical absolute shape as a no-op. Red-first regression tests pin the event, the retry, and the marker distinction.
- `RegenerateRoomCode` now takes the old code's `room_join` lock before the candidate loop (issue #396). A joiner holding the old code's admission lock could previously be
  descheduled across the swap, observe the dropped code as free, and resurrect it as a duplicate room seated as creator. Rotation now holds old-code → candidate-code in a
  deadlock-free order, so an in-flight old-code admission resolves the room pre-swap. A red-first regression test pins the serialization.
- Application room-cap lock acquisitions and failures now increment the shared `signal_fish_room_cap_lock_acquisitions_total` and `_failures_total` counters (issue #396). The game-
  and server-cap locks were counted; app-cap activity was invisible, so a storage stall on the app-cap lock could not alarm.
- The application room-cap lock now keeps its lease renewed across the enforcement count read (issue #550 follow-up). The read previously ran before the renewal guard existed, so a
  stalled storage call could let the lease expire and a second claimer pass the same cap check, overshooting the application room ceiling.
- The authority `RegenerateRoomCode` operation now keeps its `room_join:{game}:{candidate}` lease renewed across the storage swap (issue #550 follow-up). The hold previously had no
  renewal, so an expired lease silently voided the mutual exclusion against a joiner racing the same candidate code.
- A player banned while disconnected could restore their own seat through the reconnection claim path (issue #525, found by the #396 cross-feature seam sweep). The reconnect
  restore transaction re-checked only the authority-kick tombstone, never the room ban list — and the tombstone cannot cover every arrival order: `BanPlayer` commits the durable
  ban write and the record tombstone in two separate room-mutation-gate holds, and a teardown re-arm after a raced eviction carries a fresh record that no tombstone ever touched.
  The restore now re-reads the ban under its room-mutation gate hold and refuses with `BANNED`, so a recorded ban refuses every restore and the only way back into the room is the
  fresh-join perimeter after an unban. The record itself is left intact, so a mid-window unban can still honor the credential. A red-first regression test pins the invariant.
- The shipped Docker image no longer hard-disables the security gates via `ENV SIGNAL_FISH__SECURITY__REQUIRE_METRICS_AUTH=false` and `ENV
  SIGNAL_FISH__SECURITY__ENFORCE_APP_ID_ALLOWLIST=false`: every default container run was fail-open (any client could connect under any app label; metrics served unauthenticated),
  silently inverting the compiled fail-closed defaults and overriding any mounted config for operators who did not know the image shipped them. The image now ships no
  `SIGNAL_FISH__*` ENV defaults at all — compiled defaults stand (both gates on); deployments that genuinely want open mode set the documented environment overrides or a mounted
  config. The BuildKit `check=skip=SecretsUsedInArgOrEnv` directive, present only to suppress scanner warnings about those ENV lines, is removed with them. A structural test pins
  the image to stay free of `SIGNAL_FISH__*` ENV configuration (issue #515). Note the companion `docker-compose.yml` deliberately mounts `config.example.json`, which disables both
  gates _visibly in that file_ — the documented local-development posture; the image itself carries no defaults either way.
- `docker-compose.yml` now sets `stop_grace_period: 60s` for the signaling service: Docker's 10-second default SIGTERM timeout elapses while the default 30-second drain is still
  settling close frames, so clients lost the coded `4000` closes and `GoingAway` advisories on every compose-driven restart (issue #521).
- The delivery-contract trace recorder (feature `trace-validation`) now ends its projection at the first divergence label (`queue-close-observation-order-race`,
  `enqueue-completed-before-dequeue-observed`, `full-observation-order-race`, `untraced-v2-queue-item`, `overlapping-enqueue-dequeue`,
  `enqueue-observation-order-diverged-from-fifo`). Every later observation is recorded verbatim with no guard evaluation, and race-labeled attempts keep their correlation, so a
  physically enqueued item's write stays attributed instead of cascading imprecise `untraced-v2-queue-item` / `enqueue-observation-order-diverged-from-fifo` labels onto innocent
  subsequent events. Rejected traces already failed replay before this change; only their diagnostic narrative improves (issue #509).
- Config admission no longer accepts credentials and file paths it cannot honor (issue #396): a `security.metrics_auth_token` with leading or trailing whitespace is rejected at
  startup instead of being admitted (the endpoint compares the raw string, which Bearer clients cannot reliably present) and a `security.transport.tls` path (`certificate_path`,
  `private_key_path`, `client_ca_cert_path`) with surrounding whitespace is rejected instead of passing the existence check on its trimmed view while the loader reads the
  configured path verbatim.
- Config admission rejects two more silently-dead security settings (issue #396): `security.transport.tls.client_ca_cert_path` configured while `client_auth` is `none` (the CA
  bundle would never be loaded, falsely suggesting a pinned trust anchor), and relay labels (`relay.default_relay_type`, `relay.game_relay_mappings` keys and values) that are
  blank, control-bearing, or over 256 bytes — they are echoed verbatim into room-state metadata, so an absurd label could push every room-state payload past
  `max_outbound_message_size` and disconnect recipients. TLS client-auth errors now spell the mode in configuration grammar (`optional`/`require`) via `Display` instead of Rust
  `Debug` casing.
- `TransferAuthority` now sequences its `AuthorityChanged` announcement through the room's event lane instead of delivering it after releasing the room mutation gate (issue #396).
  A departure of the freshly granted authority could previously commit and announce the cleared role between the role write and the announcement; live members then kept a stale
  authority view (`Some(departed)`) that no later event corrected, so their moderation operations kept failing `NOT_ROOM_AUTHORITY` and nobody issued the `AuthorityRequest` that
  would have repaired it. The announcement is replay-recorded in the same sequenced position, and the former authority's correlated result follows the announcement as before.
- Authority kick and ban no longer evict a target from the wrong room (issue #396). A storage-failed detach can leave a stale durable seat in the authority's room after the
  target's connection has left; if the target then joins another room before the detach-backlog repair runs, the eviction classified the target as routed and removed its LIVE
  membership in the other room — wrong `PlayerLeft`, wrong-room re-planning, and a `4007 kicked` close — while the stale row survived. The eviction now re-reads the target's route
  after the reconnection tombstone and removes only stale residue: the target's live membership, reconnection credential, farewell, and connection in its actual room are untouched.
- The TLS serve stack now enables HTTP/2 RFC 8441 extended CONNECT to match the plain stack (issue #396). Its ALPN configuration advertises `h2`, but the h2 builder never enabled
  the CONNECT protocol, so a `wss://` client negotiating HTTP/2 received a rejected WebSocket upgrade and had to fall back to HTTP/1.1 while the plain path accepted the same
  upgrade.

## [0.8.0] - 2026-09-01

### Added

- Public Rust API: `config::MAX_CREDENTIAL_TTL_SECS` bounds `turn.credential_ttl_secs` at 24 hours when TURN is enabled; startup validation now rejects a pathological TTL whose
  mint would otherwise saturate into an effectively never-expiring credential, defeating the short-lived-credential scheme (issue #396).
- Panic-repair parity for the spectator detach transaction: a panic after the durable removal commits is completed by compensation (local role removal plus the one
  delivery-generation advance the transaction never ran) instead of leaving a live connection wedged out of re-spectating until it retries or disconnects — the same containment
  every other multi-step write transaction already had (issue #396).
- Public Rust API: `auth::InMemoryRateLimiter::check_rate_limit_at` and `cleanup_at` accept an explicit timestamp so embedders and tests drive sliding-window expiry
  deterministically; the existing `check_rate_limit`/`cleanup` remain thin clock-reading wrappers (issue #495).
- Public Rust API: `protocol::Room::is_expired_at` accepts an explicit instant so embedders and tests evaluate room-expiry boundaries deterministically; the existing `is_expired`
  remains a thin wall-clock wrapper and the server's own GC already decides on monotonic liveness stamps (issue #498).
- Injectable-time convention extended to chrono wall clocks: every production `Utc::now()`/ `Local::now()` read in server code is classified at the site (durable record / embedder
  convenience) or converted, and `tests/clock_source_scan.rs` now fails any new unallowlisted production chrono clock read or clock-hiding chrono import (issues #498, #495).
- Deterministic-time convention: `.llm/context-testing.md` codifies the two sanctioned patterns (tokio paused clocks for async logic, `*_at` timestamp injection for sync logic),
  pinned by a new `tests/clock_source_scan.rs` hygiene guard that fails any new std clock import or qualified std time use in server code outside a reasoned allowlist (issue #495).
- Devcontainer agent tooling: Codex, OpenCode, and Nanocoder install to a user-owned npm prefix (no sudo) at the latest npm version on create and refresh on every launch through a
  registry version-check fast path that keeps launches fast and works offline; the pinned, checksum-verified GitHub MCP server is wired into every harness (Codex, Claude Code,
  Copilot, VS Code, OpenCode, Nanocoder). The contract is enforced by `tests/agent_tooling_guards.rs`, extended `scripts/check-tooling-parity.sh` (CI), shellcheck coverage of
  `.devcontainer/*.sh` in `scripts/validate-ci.sh`, and the `devcontainer-agent-tooling` LLM skill.
- Public Rust API: `server::run_drain_choreography` lets embedders run the shipped binary's exact shutdown drain sequence, with `EnhancedGameServer::has_active_socket_tasks` and
  `config::defaults::RELAY_ENVELOPE_HEADROOM_BYTES` in support (issue #396).
- Reference clients: creators can pass `--max-players` (native and browser) to leave open seats in finalized rooms for late seat-fill joins; rejected in join mode and below
  `--peers` (issue #451).
- Protocol v3 room-operation correlation: wrap join, leave, reconnect, and spectator commands in a UUID and receive exactly matched terminal results (issue #395).
- Configurable aggregate outbound payload limit, advertised via `/v2/client-config`, `/v3/client-config`, the HTTP upgrade response, and `ProtocolInfo`; oversized messages are
  rejected whole with close code `1009` instead of truncated (issue #399).
- New `ROOM_SESSION_INCOMPATIBLE` wire code: seat-fill joins into finalized rooms from clients that did not negotiate the room's protocol, topology, and transport are refused
  instead of being seated on a silently split data path; new `seat_fills_rejected_incompatible` and `mixed_path_members_observed` metrics count rejected incompatible seat fills and
  observed mixed-path members (issue #421).
- Startup warnings: token binding over plaintext `ws://` only provides replay ordering, not authentication, and disabling every liveness mechanism at once leaves dead clients
  un-reaped (issues #462, #465).

### Changed

- Startup validation of `session.ice_servers`, `turn.urls`, and `turn.stun_urls` now rejects URLs containing whitespace or control characters anywhere (for example `"turn: host"`
  or an embedded NUL): browsers parse `RTCIceServer.urls` with the WebRTC ICE grammar, so admitting such a URL at startup broadcast an ICE entry that could only throw at client
  `RTCPeerConnection` construction or die silently at gather time (issue #396).
- Exported Prometheus HELP for `signal_fish_websocket_backpressure_events_total` no longer claims the parked message was still delivered: a backpressured wait can also resolve as a
  channel-closed, fail-closed, or cancelled loss, and the HELP now points at the drop and channel-closed counters. The drop counter's HELP enumerates cancelled backpressured waits
  (for example shutdown drain) among its causes — those recipients are not at fault (issue #396).
- Room readiness toggles from a non-member are refused with `ROOM_NOT_FOUND` instead of silently minting an empty ready entry for a live room and publishing a stale
  `LobbyStateChanged` snapshot; a membership row that vanished mid-toggle (teardown race) is now a loud refusal instead of a no-op the client believes took effect (issue #396).
- Room readiness snapshots (`RoomJoined` / `Reconnected` / `SpectatorJoined`) that straddle a `StartGame` commit report the durable finalized ready set instead of an all-unready
  game: the snapshot's coordinator read falls back to the persisted room record when the start transaction has already dropped the live ready entry (issue #396).
- In-memory database cleanup-claim dedupe keys off a uniform monotonic re-claim window (5 minutes from the claim, inclusive expiry) instead of a wall-clock bucket id, and the
  retention prune runs on monotonic elapsed time: an NTP step can no longer shorten, extend, or revive a dedupe window. Re-claim now becomes possible exactly 5 minutes after a
  claim (previously anywhere from 0 to 5 minutes depending on where the claim landed in its wall-clock bucket) (issue #498).
- Dashboard metrics staleness is decided from the snapshot's monotonic capture instant instead of the wall clock, so a wall-clock step cannot flag a fresh cache stale or keep a
  dead one fresh; the reported `fetched_at` wall stamp is unchanged (issue #498).
- Devcontainer: `opencode.json` now forwards `GITHUB_PERSONAL_ACCESS_TOKEN` into the pinned GitHub MCP server's environment, so opencode-harness sessions start authenticated
  instead of falling back to the interactive OAuth device-authorization flow every session (issue #496). The pass-through is enforced by `tests/agent_tooling_guards.rs` and
  `scripts/check-tooling-parity.sh` and documented in the `devcontainer-agent-tooling` skill and the context Tooling Parity Rules.
- Documentation: the application UUID's meaning under allowlist versus open policy (issue #464), the enforced lowercase-hyphenated `operation_id` encoding, byte-unit name limits,
  the room rate limiter's fixed-window semantics, the activity reaper's enforced liveness contract, and the deliberate absence of spectator-name uniqueness.
- Startup validation guards for the config-admission seam: `server.default_max_players` must be positive and must not exceed `protocol.max_players_limit`, and
  `server.inactive_room_timeout` must be positive. A mispairing or zero previously passed `--validate-config` and then rejected every default-capacity room with `InvalidMaxPlayers`
  at request time, or let room GC delete occupied rooms between activity refreshes (issue #396).
- Startup validation rejects `security.transport.token_binding.subprotocol` values with leading or trailing whitespace: the padded name could never match a client offer, silently
  disabling optional token binding or locking out required binding (issue #396).
- `signal_fish_dashboard_cache_age_seconds` is absent until the dashboard cache's first successful refresh instead of reporting a misleading fresh-looking `0` (issue #396).
- **Breaking (Rust API):** Reject safety-critical invalid settings passed directly to `EnhancedGameServer::new` before storage initialization or background-task startup, matching
  the runtime invariants enforced for file-loaded configuration; embedders must correct invalid caps, intervals, protocol limits, ICE/TURN policy, token binding, or app
  registrations (issue #484). The shared validator also now rejects log-unsafe `allowed_apps` IDs (control characters or IDs over 256 bytes) on both the loaded-config and
  constructor paths.
- **Breaking (Rust API):** `config::load()` now returns `anyhow::Result<Config>`. A present-but- invalid configuration source — unparsable JSON in a file, stdin, or
  `SIGNAL_FISH_CONFIG_JSON`; an unreadable config file; or a type-mismatched value after merging and `SIGNAL_FISH__*` environment overrides — is now a hard startup error naming the
  offending source or knob (via `serde_path_to_error`). Previously any such error was logged and the ENTIRE configuration was silently replaced with compiled defaults, reverting
  every operator setting while the process appeared healthy. Absent sources still fall through to defaults unchanged. Supplying both a canonical and a legacy app-access key in one
  source is now the same hard error instead of an enforced empty-allowlist substitution.
- `websocket.batch_interval_ms` is now rejected at startup above 60000 (1 minute) when `websocket.enable_batching` is true: an oversized coalescing window could overflow the
  `Latest` batch deadline and park the v3 data lane until queue progress. Previously such a config started and degraded silently (issue #396).
- A reconnect whose room is deleted between the existence recheck and the membership restore is now refused with `ROOM_NOT_FOUND` — parity with the join path — instead of a
  misleading storage fault (issue #396).
- A duplicate or post-message `Authenticate` is now refused with a coded `INVALID_INPUT` error frame instead of being silently ignored, so clients no longer hang until the idle
  deadline (issue #468).
- A negotiated-v3 connection sending `RoomOperation` without the negotiated capability now receives `INVALID_INPUT` naming the capability instead of the misleading
  `UNSUPPORTED_PROTOCOL_VERSION`.
- Game data from unseated connections (not joined, spectating, or mid-teardown) is answered with `NOT_IN_ROOM` instead of being dropped silently.
- Contradictory message-cap pairings are rejected at startup: a `max_message_size` above `max_outbound_message_size` previously admitted relayed traffic that was then rejected on
  every recipient with `1009`.
- `PeerTransportStatus` fan-out no longer holds room mutation gates, so one slow recipient's fan-out leg no longer stalls concurrent `JoinRoom`, `LeaveRoom`, `PlayerReady`, and
  `StartGame` operations (issue #463).
- **Breaking:** Removed never-wired metric exports that permanently reported zeros: the queries, room-creation/join/query latency, and `errors_*` families, the JSON
  `performance`/`errors` objects, and their dead helper APIs.
- **Breaking:** Removed more unwired or impossible metric series (distributed-lock extend failures, relay client-id reuse/exhaustion, JSON `relay_health`, cross-instance membership
  cache) and their public Rust types, fields, and increment methods, and wired the distributed-lock cleanup and release-failure counters to real events; `DistributedLock::release`
  returns `true` only for an owned-lease removal.
- **Breaking:** Startup validation rejects zero-valued caps that silently disabled features: `max_connections_per_ip`, `max_rooms_per_game`, room-creation/join/signal budgets,
  name-length and player limits, per-app overrides, `reconnection_window = 0`, and `batch_size = 0` with batching enabled (issues #430, #431).
- **Breaking:** Removed the never-wired cross-instance deduplication seam (`DedupCache`, its `coordination.dedup_cache` configuration block, and its always-zero counters).
- **Breaking:** App IDs containing control characters or exceeding 256 bytes are rejected with `INVALID_APP_ID` in every policy mode, and anomalous app-ID log fields render escaped
  instead of raw, so log forgery via newlines or ANSI escapes is closed.
- **Breaking:** Embedder-facing API shape changes: `deliver_or_disconnect` takes `&Arc<ServerMetrics>`; `max_outbound_message_size` and `requested_capabilities` were added to
  config and message structs; `ServerMessage::ProtocolInfo` stores its payload in a `Box`; `admin_user_exists` was removed; retry-success metrics report `null` before the first
  attempt instead of a fabricated `100%`; `EncryptedSecret` metadata is now authenticated, so bundles encrypted by a previous version no longer decrypt and must be re-encrypted
  when upgrading; `MetricsQuery.timeRange` was removed from `/metrics`; `dashboard_cache.refresh_count` is wired to the real refresh counter and the hardcoded-zero `refresh_errors`
  stub field was removed.
- Dispatching a `Reconnect` frame through `EnhancedGameServer::handle_client_message` is now refused fail-closed with `RECONNECTION_FAILED` instead of half-reconnecting: the
  message router cannot update the socket's identity, so reconnection stays exclusive to the connection task (issue #396).
- Unauthorized-metrics and rejected-upgrade warnings are throttled per source (60-second window with a suppressed-repeat count) so anonymous request loops can no longer amplify
  operator log volume (issue #411).
- `/health` now routes to the real health handler instead of the static catch-all banner; `/v2/health` remains equivalent.
- The `Authenticated.rate_limits` projection and docs now state that per-app handshake limiting is enforced only when `rate_limit_per_minute` is configured, and
  `signal_fish_game_data_messages_total` counts admission-time acceptance (no values changed).
- Dependencies: refreshed compatible Rust dependencies (including `webrtc`/`rtc` 0.20.3 and `uuid` 1.24.1, and the yanked `chacha20` 0.10.1 lockfile pin bumped to 0.10.2) and
  GitHub Actions; the crates.io source archive shrinks by excluding test-only modules (issue #397).

### Fixed

- Fix the process hanging forever after a completed SIGTERM drain when any client holds a stalled connection (for example one parked mid-HTTP-request with partial bytes buffered):
  the plain-TCP serve future is now raced against a post-drain settle bound and exits with a loud error when the listener has not stopped within it, and the TLS server's graceful
  shutdown passes the same bound instead of waiting forever for every connection to end (issue #396).
- Fix background drain/cleanup task panics being silently swallowed during shutdown (exit code 0, no log): a panicked drain choreography or reaper now surfaces its `JoinError` and
  the process exits with a truthful error instead of reporting a clean shutdown (issue #396).
- Fix `--print-config`/`--validate-config` panicking with exit code 101 when stdout is unwritable (full disk, closed file descriptor, dead pipe in a container): CLI output now
  reports the write failure and exits 1, and the validation-failure path can no longer panic on a broken stderr either (issue #396).
- Fix the TLS startup log claiming "Server started" before the listener bind and TLS setup have succeeded (a log scraper could read a successful start that never happened), and the
  `legacy-fullmesh` feature deriving its sibling port with a saturating add that collides with the main listener at port 65535: the mode is now refused with a loud error and the
  main server starts normally (issue #396).
- Fix room storage commits that could tear under future cancellation: room creation, player and spectator joins/leaves, activity refresh, and room deletion now acquire the
  monotonic liveness guard before the first mutation, so a dropped future can no longer commit the primary row change without its liveness stamp (degrading GC to the wall-clock
  fallback) or delete a room while leaving an orphaned liveness entry that no sweep ever removes (issue #396).
- Fix reconnect identity swaps silently stomping a live connection entry under the restored id: the swap now refuses (`RefusedTargetOccupied`) before any map mutation — mirroring
  the rollback sibling's collision check — leaving the transient connection intact and the reconnection record spendable for a retry (issue #396).
- Fix the `heartbeat_updates` metric label claiming "updates performed" while the counter fired before the persistence attempt: the field docs now state the truthful semantics
  (throttle windows consumed, failed persistences included) (issue #396).
- Fix devcontainer image builds failing with `nvm is not compatible with the "NPM_CONFIG_PREFIX" environment variable` during the Node feature install (features install in layers
  appended after the Dockerfile): the user-owned npm prefix is now runtime-only (`containerEnv` + `configure_user_npm_prefix`), the Dockerfile may never export it, guards in
  `tests/agent_tooling_guards.rs` and `scripts/check-tooling-parity.sh` forbid a build-time export, and a new Dev Container Build workflow
  (`.github/workflows/devcontainer-build.yml`) builds the image on `.devcontainer/**` changes and monthly to catch this class of feature-install failure and upstream image/feature
  drift.
- Fix player-name uniqueness to use full Unicode canonical caseless matching, so fold-equivalent names such as `Straße`/`STRASSE` and Greek sigma variants cannot coexist while
  compatibility-only equivalents remain distinct (issue #485).
- Fix file-logging initialization to continue with stdout logging when the configured file cannot be opened instead of panicking during process startup (issue #486).
- A control-lane busy period no longer closes healthy connections with `4002 slow_consumer`: parked `DeliveryReport` carriers are bounded by write progress instead of queue age.
- A serve future returning mid-drain no longer aborts the committed shutdown drain (which used to drop every connected client with no `GoingAway` advisory and no coded `4000`
  closes), and the grace wait is skipped when no socket handler is live.
- Closed the reaper-versus-reconnect identity-swap race that could kill a freshly reconnected player with a stale close code; the pin now tears down only the transient socket and
  the one-time token stays spendable (issue #396).
- Reconnect and spectator-join attempts during a shutdown drain are refused with `SERVER_DRAINING` before consuming the one-time token or publishing a role that teardown would
  immediately strip.
- A client that exhausts its rejection-detail budget now receives truthful guidance instead of a message implying that valid signaling was throttled.
- A spectator-admission panic rolls back the unpublished durable row and still delivers the client's terminal `SpectatorJoinFailed`, instead of leaking a capacity-consuming ghost
  row.
- Zero delivery stamps are rejected on the v3 text carriers exactly like the binary encoders, so a partial stamp can no longer ride the JSON fallback, and pre-v3 queues can no
  longer observe any v3-only server-to-client frame through the omission-report flush paths.
- `security.max_outbound_message_size` must now exceed `security.max_message_size` by at least the fixed relay-envelope headroom, closing the class where a legal frame closed
  innocent recipients with `1009 outbound_message_too_large`; deployments with equal or near-equal caps must widen the pairing before upgrading.
- Every close path now flushes coalesced omission reports, keeping the "a closing connection flushes them too" promise even when teardown races a `1009` close.
- Client-initiated WebSocket pings now refresh activity-reaper liveness, so ping-only healthy clients are no longer evicted with `4003 activity_timeout`.
- Readiness snapshots fail closed on storage errors instead of fabricating stale "still ready" state in `RoomJoined`, `Reconnected`, and `SpectatorJoined`.
- A reconnecting sender's resumed epoch is visible atomically with the identity reassignment, and a stale terminal unroute can no longer publish a foreign room's relay stamp as a
  phantom `PlayerLeft` watermark.
- Contract-accounting repairs: `rooms_deleted_total` counts real deletions, targeted cross-inst- ance bus delivery is room-scoped, dropped servers release their cache and tasks
  promptly, unregistered ids stop bypassing the heartbeat persistence throttle, and `ProvideConnectionInfo` persistence failures surface `INTERNAL_ERROR` instead of pretending
  success.
- Overflowed duration configurations now saturate to effectively unbounded instead of inverting into already-expired deadlines that immediately closed every fresh connection.
- Inactive-room garbage collection keys off monotonic activity, so clock corrections or host suspend/resume can no longer delete occupied rooms or extend idle rooms past their
  timeout.
- Delivery-pipeline cancellations now resolve exactly once as accounted drops instead of vanishing without ledger notice, and a v2-to-v3 negotiation while parked no longer discards
  genuine capacity-release evidence as a slow-consumer eviction (issues #416, #417).
- A finalized room's sticky session decision survives a last-published-member departure until storage empties, instead of downgrading pending members to the relay floor.
- Room-operation coordination no longer fails with `INTERNAL_ERROR` behind a leaked distributed- lock key; the per-room mutation gate is the single serializer (issue #414).
- `CircuitBreaker`: only genuinely consecutive failures open it, the open window is anchored at the transition, `reset()` invalidates stale outcomes, and half-open admission cannot
  be stolen or wedged (issue #403).
- More correctness repairs: join-versus-GC races report `ROOM_NOT_FOUND`, in-memory lock leases no longer start before contention completes, cleanup races preserve reconnectable
  rooms, oversized rejected frames no longer refresh liveness, NFD spellings of taken player names are rejected, TURN credentials fail closed on HMAC errors, and drain observers
  bound overflowed deadlines to one grace window.
- Protocol contract correction: `JoinRoom.relay_transport` is a compatibility-only hint the server ignores; new clients should omit it (issue #393).
- Reference clients re-issue `StartGame` after readiness invalidations instead of latching after one send, unblocking lobbies exactly when the server's readiness re-check mattered
  (issue #449).
- In-memory coordination-lock leases expire on the monotonic clock, so wall-clock steps (NTP corrections, host suspend/resume) can no longer silently extend a held join-admission
  lease into same-code `ROOM_CREATION_FAILED` retry exhaustion, or expire a live lease mid-critical-section (issue #396).
- The Fortress WASM browser interop gate bounds stalls as a rate (at most 20 per-mille of confirmed frames) instead of an absolute count of one, so isolated shared-runner
  contention can no longer fail an otherwise-healthy released run while systematic stalling regressions still do (issue #488).

### Security

- Update `h2` to 0.4.16 to address RUSTSEC-2026-0258.

## [0.7.0] - 2026-08-16

### Added

- Add deterministic stalled-join and Linux process-pause delivery evidence. Fresh admission now proves its exact baseline before a stalled incumbent's eviction, targeted retry
  preserves every healthy peer, and an ignored real-server `SIGSTOP`/`SIGCONT` scenario accepts only a causally complete protocol-v3 stream before clean teardown. The native JSONL
  contract now exposes validated delivery stamps and reports, semantic negative controls falsify silent holes and sequence/lifecycle regressions, and nightly diagnostics are
  retained as artifacts (issue #374).
- Add exhaustive formal verification for legacy application-owner rollback
  composition. The production-shaped model reaches multiple pending durable
  detaches while proving that at most one carries owner-rollback provenance,
  then checks cleanup, adoption, reconnect takeover and rejection, deletion,
  and the authoritative quota-counting corollary. Five independent expected
  failures pin stale snapshots, duplicate provenance, a skipped live-route
  re-read, cleanup overtaking a delayed requeue, and deleted-room resurrection
  (issue #220).
- Add a strict, payload-free protocol-v3 sequencing trace for production-shaped receiver observations. Focused real-socket scenarios record anonymous watermarks, exact classified
  gaps, lifecycle epochs, and reconnect snapshots; a bounded fail-closed compiler replays them against a TLA+ receiver-view refinement and proves four independently seeded
  divergences non-vacuous (issue #220).
- Add end-to-end WebSocket upgrade diagnostics for operators. Every application-handled acceptance or deliberate HTTP rejection now returns and logs one correlation ID, exact
  outcome, status, and transport peer address (not an inferred forwarded client address), while JSON/Prometheus counters conserve attempts across accepted, Origin, drain, and
  token-binding results. A tested concurrent probe uses fresh RFC 6455 keys, verifies each complete handshake, and emits a non-secret client attempt ID for proxy-log correlation;
  it ignores default curl configuration files, validates only the final response header block, excludes non-allowlisted response headers and raw transport stderr from failure
  evidence, and preserves response time after the DNS/TCP/TLS connection budget. A scheduled public-path workflow distinguishes a healthy HTTP route from working TLS/proxy
  WebSocket admission (issue #367).
- Add exhaustive connection-generation-aware coverage for a finalized v3 mesh member reconnecting on v2. The fresh v2 socket receives no v3-only session plan, capable incumbents
  receive exact peer refreshes that exclude it, and a real-WebSocket regression preserves frozen-v2 reconnect fields plus relay gameplay. Three semantic expected-failure models
  keep wire gating, fresh capability use, and complete incumbent publication independently non-vacuous (issue #220).
- Add exhaustive session-model coverage for capability-downgrading reconnects. The ordinary disconnect/failover/reconnect composition must publish against the fresh relay-only
  profile while restoring original join priority and preserving a live successor authority. Four semantic expected-failure models keep complete publication, fresh-profile use,
  ordering, and authority guarantees independently non-vacuous, with a Rust regression pinning exact `connected_at` restoration (issue #220).
- Add exhaustive formal verification for the atomic reconnection-claim lifecycle, including duplicate claimants, invalid identity, stale claim handles, expiry cleanup, restore
  failure, and one-time consumption. Four expected-failure models keep the individual safety properties non-vacuous, with a deterministic Rust regression pinning stale-handle
  rejection (issue #220).
- Add formal verification and deterministic concurrency coverage for exact two-phase room publication transactions and the process-local room-event mutation handoff. Publication
  checks cover solo, empty-member, one-phase, phase-one-only, and full batches; pin complete pre-hook reservation, canceled-attempt retry, final route-generation validation
  (including zero-frame members), zero publication on hook rejection or error, phase ordering, exactly-once degraded-delivery callbacks, and complete permit and failure accounting.
  Room-event checks pin same-room mutation and owned-job execution ordering, caller detachment, error and panic isolation, independent lanes, drain-empty handoff, and weak-registry
  replacement safety (issue #220).

### Changed

- Simplify the README and public documentation around a clear start-to-build-to-deploy path. Concise onboarding and capability pages now point to the authoritative protocol,
  configuration, and operator references instead of duplicating their detailed tables and examples, and contributor-only material no longer appears in the primary documentation
  navigation (issue #383).
- Adopt the accessible Vector design system across the README and documentation site, including the approved fish mark, favicon, responsive wordmark, self-hosted typography,
  contrast-safe light and dark themes, and preserved Material component styling (issue #204).
- Refresh compatible dependencies across every tracked Rust lockfile, remove the unused direct `once_cell` development dependency, and pin plus verify the CI `cargo-audit` version.
  The no-thread Godot fixture remains unified on its exact 0.4.5 binding stack.
- Reduce the published crate from 652 archive entries (11.1 MiB unpacked) to 92 runtime-source, operator-example, license, and Cargo-metadata entries (3.1 MiB unpacked), excluding
  development benchmarks, repository-only CI, tests, extended documentation, formal models, planning records, and reference clients while retaining the complete operator
  configuration example (issue #355).
- Reduce GitHub Actions runner allocations by removing the obsolete unused- features status alias and a no-op documentation job, and by limiting three interop-local dependency
  audits to manual dispatch. Central CI continues to audit every tracked Cargo graph on pushes, pull requests, and its daily schedule; manually selected unmerged interop refs
  retain local audit coverage (issue #345).
- Reduce representative Rust pre-commit latency by overlapping worktree discovery with hook setup and loading the line-aware panic scanner only for added panic macros or removed
  test-context guards. Untracked Rust files and Git errors still fail closed, and the hook remains PowerShell-and-Git-only (issue #318).
- Reduce relay allocation overhead whenever projection work repeats across a relay's recipients (issue #207). In addition to the shared frame cache's reduction from 680 to 472
  bytes, newly built production relays now co-own that cache with the message envelope. Eight- and 16-player JSON and binary ingress fall from three to two allocation operations
  and from 1,120 to 1,104 allocated bytes per relay; two-player ingress and the public compatibility handoff remain unchanged. On the checked-in representative workload, JSON text
  projection now pre-sizes its relay frame, eliminating three growth reallocations and reducing allocation operations from 7/8 to 4/5 in 2-/8-/16-player rooms, with 30–36% fewer
  allocated bytes. The healthy production handoff now also avoids allocating its async completion state, reducing both JSON and binary ingress from two allocations to one and
  saving another 352 allocated bytes per relay at every room size. Healthy fan-out now also borrows registered delivery handles, removing one queue-handle clone and its
  synchronization per recipient per relay; ownership is retained only for exceptional backpressure and slow-consumer cleanup. Routing contention retains the existing async
  fallback, while backpressured delivery retains its existing ordering, deadline, and cleanup semantics. Codec work and exact wire output are preserved.

### Fixed

- Fix automated release preparation so transformation validation, rollback, scope checks, and Git staging share one complete file inventory, including dynamically discovered
  lockfiles and the versioned getting-started URL. Live runs now prefer the auto-commit GitHub App client ID while remaining compatible with the existing App ID secret,
  credential-free dry runs remain available, and recovery capture can no longer mask an earlier failure. Preparation attempts now retain their queue position, pin the dispatched
  source, accept only canonical one-commit recovery branches, and reconcile ambiguous branch or pull-request mutations without repeating a write.
- Require release publication preflight to prove successful required-workflow push runs for the exact retained default-branch source. Every manual retry or human tag must resolve
  to the unique first-parent commit that introduced its package version, so missing Documentation Validation runs fail closed without approximating a historical push's changed-file
  range. Release attempts remain queued, and human tag publication follows the same gated path as manual publication.
- Prevent delayed GHCR publications and historical backfills from rolling mutable image aliases backward. `latest` now moves only for the current default-branch head, and `X.Y`
  only for the highest canonical annotated `vX.Y.Z` tag and a non-newer verified registry alias, while immutable release and commit aliases remain repairable. Manual backfills must
  be dispatched from the default branch and use the unique first-parent version-introduction commit.
- Require operators to configure the scheduled public WebSocket probe endpoint through the repository instead of shipping a deployment-specific hostname. Manual dispatch can still
  override the endpoint, and an unconfigured monitor now fails with an explicit diagnostic before probing.
- Decide reconnect eligibility from one monotonic deadline captured at the
  genuine disconnect. A host clock adjustment — an NTP step, a manual
  correction, or a suspend/resume — can no longer expire a live reconnector
  early or keep an elapsed one claimable, and validation, claiming, expiry
  cleanup, and room-GC protection can no longer disagree at the boundary. A
  reconnect attempt after the window elapses now reports the documented
  `RECONNECTION_EXPIRED`; previously the token's own wall-clock expiry, armed
  to the same instant, masked it as `RECONNECTION_TOKEN_INVALID`, so clients
  could not tell a closed window from a bad credential. Reported
  `disconnected_at` and token timestamps are unchanged (issue #373).
- Keep duplicate same-room disconnect registration from extending a reconnect deadline, reopening an active single-use claim, or consuming the replacement connection's next token,
  including when late teardown overlaps an already reserved reconnect (issue #372).
- Prevent slow or contended Miri safety runs from spuriously failing rate-limit preflight accounting when the 100-millisecond unit fixture expires between assertions. Asynchronous
  rate-limit assertion sequences now use paused virtual time, while explicit expiry coverage and production behavior remain unchanged (issue #364).
- Keep accepted native and browser reference-client run, WebRTC, handshake, and watchdog durations from expiring immediately when their absolute deadline exceeds the platform clock
  or timer range. Browser numeric flags now reject imprecise integers and long host timers advance in bounded chunks, while ordinary and zero-duration behavior remains unchanged
  (issue #360).
- Make spectator admission validate and case-normalize room codes, enforce configured game/room naming rules, and share the room-admission attempt budget. Also keep extreme valid
  idle timeouts and unrepresentably distant internal deadlines later than the process can represent instead of turning overflow into immediate idle, slow-consumer, batch-flush, or
  shutdown expiry (issue #358).
- Terminally reconcile connected players when inactive-room maintenance deletes their room. Cleanup now generation-fences relay routing, clears local assignments and reconnect
  state, closes the sockets with the distinct `4005 room_inactive` reason, and retries convergence after an interrupted sweep instead of leaving a deleted ghost room able to relay
  gameplay.
- Keep extreme configured reconnection windows valid instead of narrowing them into negative durations that expire tokens immediately. Numeric conversions that can truncate, wrap,
  or lose a sign are now rejected by the root package's all-target Clippy policy (issue #213).
- Isolate room-local routing fences so a join, reconnect baseline, replay hook, or exact session publication waiting in one room no longer blocks routing and relay progress in
  unrelated rooms. Same-room baseline, replay, watermark, and exact-membership ordering remain atomic (issues #220, #329).
- Wake a classified WebSocket receiver when its final reserved control is canceled by a concurrent room-generation transition. The receiver now observes terminal disconnect instead
  of remaining parked after every sender and permit has gone (issue #220).
- Keep selected ICE candidate-pair evidence as a native reference-client clean exit requirement after both data channels open. Gameplay exchange now starts immediately while an
  eventually consistent statistics snapshot is pending; the client retries that evidence under its existing run deadline and cannot exit successfully without the concrete selected
  path. A selected remote candidate that rtc 0.20 omits from its registry is reported as the peer-reflexive path the ICE agent dynamically learned, with its unavailable address
  left redacted instead of polling forever. The cross-platform no-STUN/no-TURN smoke gate now accepts that direct host/peer-reflexive shape only when both clients advertised
  non-empty host-only UDP candidate sets; IPv6 and TURN gates retain exact host/host and relay/relay requirements. Failures include both clients' selected pairs, advertised
  candidates, exit codes, and stderr (issues #301, #337).
- Preserve the reviewed release-preparation source when documentation or workflow changes reach the default branch before publication. Manual releases now select the unique
  first-parent commit that introduced the package version and reject shallow history or reused version boundaries instead of publishing a later tree under the prepared version.
- Prevent both reference clients from busy-spinning while an outstanding Ping is in its Pong drain grace. A connected peer's exact exchange debt now survives later departure or
  transport loss instead of becoming vacuously successful. Native, browser, and TURN interoperability runs also hold every successful client at a shared release barrier. The native
  barrier waits for completed gameplay criteria without coupling success to unrelated ICE gathering after a selected path is already connected; signal-ledger tests can opt into
  that stricter freeze independently. Browser runs preserve their full post-success linger even when barrier release occurs after the soft run deadline.

### Security

- **Breaking for token-binding clients:** Replace client-chosen token-binding keys with a server-fresh v2 challenge, HKDF-SHA-256 connection keys, one monotonic proof sequence
  across JSON and binary frames, and RFC 8785 canonical JSON. Token-bound MessagePack now uses an authenticated versioned envelope, and certificate-bound reconnect tokens can be
  claimed only by the rustls-authenticated identity that received them; a mismatch is checked atomically without consuming the valid token (issue #347).
- **Breaking:** Fail startup and `--validate-config` when TLS is enabled in configuration but the server binary was compiled without the `tls` Cargo feature, instead of silently
  serving plaintext HTTP. Newly prepared official release archives and container images now compile built-in TLS explicitly, while historical release retries preserve their
  source-owned feature set. TURN's plaintext-signaling warning uses effective runtime TLS rather than trusting configuration alone.
- **Breaking:** Stop treating client-controlled forwarding headers as verified mTLS fingerprints. The built-in listener now derives a lowercase hexadecimal SHA-256 fingerprint from
  the authenticated rustls leaf certificate and supports `require_client_fingerprint=true` when token binding is mandatory, built-in TLS is active, and client authentication is
  optional or required. Missing certificates and subprotocol opt-outs are rejected, conflicting request headers cannot override transport identity, and rotated certificates
  invalidate proofs bound to the previous fingerprint. Fingerprint-bound connections initially advertised JSON game data only and rejected unsigned binary frames. Replay-resistant
  channel keys and certificate-bound reconnect tokens were intentionally out of scope for issue #344 and are addressed by the issue #347 entry above.
- Enforce `security.cors_origins` on browser WebSocket upgrades at both `/v2/ws` and `/v3/ws`, using the same parsed policy as HTTP CORS responses. Disallowed origins now receive
  HTTP 403 and malformed allowlists fail configuration validation; origin-less native clients remain compatible (issue #319).

## [0.6.0] - 2026-08-08

### Added

- Add exhaustive formal verification for classified outbound queue capacity-deadline arbitration (issues #220, #290), proving that continuous pre-deadline progress survives
  scheduler delay, refills invalidate stale evidence, and deadline validation plus admission remain atomic. A seeded model of the former timer-first defect must still produce the
  exact false `SlowConsumer` counterexample.
- Report every advertised local ICE candidate on the client's JSONL event stream as `local_candidate` (`peer`, `candidate_type`, `address`, `port`, `protocol`), emitted after the
  relay so the set describes what the remote side can actually see (issues #275, #276). The relay-only TURN cells now require the positive control to advertise relay candidates and
  only relay candidates, and the mismatched-secret control to advertise none; the IPv6 cell requires no IPv4 entry in the advertised set, closing the gap where a `--ip-family`
  regressed to a no-op could still pass on a dual-stack host.
- Prove the native reference client on every supported desktop platform and over IPv6 (issue #271). A locked Windows/macOS matrix now builds, lints, and unit-tests `clients/native`
  on the exact repository MSRV, alongside the pre-existing Linux interop job — neither the root CI matrix nor those cells built that standalone crate off Linux. A new
  interoperability cell drives two real client processes with the new `--ip-family ipv6` selector, so only IPv6 host candidates can be advertised, and requires a host/host pair of
  concrete dialable IPv6 addresses plus the exact reliable and unreliable exchange. The client now reports each selected candidate's address alongside its type, and a runner
  without IPv6 loopback fails the cell with an actionable message instead of skipping it. Windows and macOS now also build the real server and run the smallest complete live mesh:
  two client processes must select a direct host/host pair and exchange exact traffic on both SCTP data channels. The larger topology, fault-injection, TURN, browser, and IPv6
  matrices remain Linux-specific evidence (issue #275).
- Add a deterministic TURN-only WebRTC interoperability gate (issue #239). Two native clients must select relay candidates through a digest-pinned local coturn, exchange exact
  reliable and unreliable data, and retain a live WebSocket relay floor; a mismatched-secret control must fail WebRTC and use that fallback for the asserted coturn
  authentication-rejection reason. After explicit dependency provisioning, the proof runs offline and does not validate production TURN infrastructure.

### Changed

- Advance both pinned Fortress Rollback compatibility fixtures to 0.12.0 (issue #309), preserving the native multiprocess and Godot no-thread WASM gameplay oracles while replacing
  the unmaintained `bincode` graph with `bincode-next` and removing the obsolete advisory exceptions. The daily and pull-request security jobs now apply both Cargo policy and
  RustSec scans to every tracked Cargo lockfile, including exact-release fixtures.
- Make live-reference-client interoperability failures actionable (issue #301). A missing native WebRTC candidate pair now reports the client's exit code, stderr, full event
  progression, and advertised ICE candidates. The hosted Fortress/Godot WASM gate permits one recovered prediction-window denial but fails on any repetition; its zero-wait,
  progress, throughput, queue, rollback, checksum, conservation, and error oracles remain unchanged. The expanded acceptance-threshold report and browser configuration use schema
  version 3, so stale v2 exports fail closed instead of silently omitting the new stall boundary.
- Refresh the browser reference client's runtime and development toolchain: Playwright Core 1.62.1, TypeScript 7.0.2, Prettier 3.9.6, and Node.js 26 type definitions. The supported
  Node.js floor remains 20.
- Exempt macOS from the 16-player matrix's wall-clock p99 relay-latency ceiling (issue #274); Linux and Windows still gate it. On hosted macOS the same
  `message_pack-16p-clean-30hz` cell measured 322,391us and 261,754us on two runs while the `json-16p` cell in the same process measured 26,019us and Linux measures ~7,000us: a 12x
  intra-run spread that tracks runner tenancy, not relay behavior. Every correctness oracle — exact delivery ledgers, conformance audit, zero backpressure, zero slow-consumer
  eviction — still runs on all platforms, and every cell's `p99_us` stays in its per-cell diagnostic line on every platform.
- Raise the exact Rust MSRV from 1.89 to 1.91 and migrate the standalone native reference client from webrtc-rs 0.17 to 0.20 (issue #268). The port preserves the matchbox candidate
  wire shape, deterministic ICE crippling, generation fencing, and native/browser/TURN interoperability while adopting the 0.20 async peer-event handler and poll-driven
  data-channel API. Concrete active interface binds preserve usable zero-STUN host candidates without advertising wildcard addresses, including scope-correct global and loopback
  IPv6 candidates.
- **Breaking:** Fence protocol-v3 WebRTC signaling with a required `SessionPlan.generation` UUID carried by every client and server `Signal` envelope (issue #258). Clients must
  rebuild retained WebRTC pairs when the authoritative generation changes, use the refreshed ICE/TURN credentials, and discard delayed signals from older generations. The reference
  clients also bound pre-connection signal buffers and drop signals for peers outside the current plan; protocol-v2 wire bytes remain unchanged.
- Reduce relay allocation work for the universal WebSocket fallback (issue #207). MessagePack-to-JSON projection now pre-sizes its output and eliminates all 3/6 growth
  reallocations in 2-/8-/16-player mixed-format rooms, reducing allocation operations from 18/28/28 to 15/22/22 and allocated bytes by 17–20%. Repeated frozen-v2 JSON and Rkyv
  relays also skip a no-op frame cache, reducing 8-/16-player operations from 4 to 3 and bytes by 51%/41%. The ingress-to-queue handoff now borrows its one-shot builder instead of
  heap boxing it while retaining the original public boxed compatibility seam, and the healthy path walks the guarded routing snapshot directly instead of copying every recipient
  into a temporary vector. The isolated handoff now measures 1/2/2 operations and 352/1,032/1,032 allocated bytes at 2/8/16 players; separate JSON and binary production-ingress
  cells, including message-envelope construction, measure 2/3/3 operations and 648/1,328/1,328 bytes. Exact message variants, delivery accounting, backpressure concurrency, routing
  snapshots, and cancellation behavior are checked, and no relay-latency improvement is claimed without an independent timing measurement.
- Reduce memory-allocation work for frozen-v2 JSON and Rkyv binary relays (issue #207). The server now removes one allocation operation in two-player rooms, two in 8-/16-player
  rooms, and one payload-sized copy per relay: measured operations fall from 4 to 3 for two-player rooms and from 6 to 4 for 8-/ 16-player rooms, while allocated bytes fall by
  38–70%. Exact wire bytes, delivery accounting, queue drainage, and the v3/MessagePack paths are unchanged.
- Refresh the pinned nightly analysis toolchain and its local documentation (issue #243). Miri, AddressSanitizer, cargo-udeps, and cargo-fuzz now use `nightly-2026-08-01`;
  cargo-udeps 0.1.61 validates all targets and features, the fuzz workflow smoke-runs all four declared targets, and policy tests prevent partial pin or fuzz-target inventory
  updates.
- Reduce binary relay serialization allocation operations by pre-sizing the MessagePack envelope from the known opaque payload length (issue #207). Direct protocol-v3 binary relays
  now use 5–6 allocation operations instead of 10–11, while 8- and 16-player mixed-format relays use 28 instead of 37. Allocated bytes fall by 26–39% for direct binary traffic and
  8–9% for mixed traffic; emitted wire bytes remain identical, and capacity-overflow errors remain distinct from allocator failures during initial reservation and fallback buffer
  growth while preserving allocator diagnostic context.

### Fixed

- Prevent release preparation from opening a test-red or semver-incompatible pull request (issue #305). The workflow now runs the release and standalone lockfile identity tests
  against the prepared tree before pushing it, and `**Breaking:**` Unreleased notes reject a patch bump during `0.x` or any non-major bump after `1.0`.
- Keep the generated and documented error-code contract limited to codes the server can emit (issue #300). `INVALID_TOKEN`, `AUTHENTICATION_REQUIRED`, `APP_ID_EXPIRED`,
  `APP_ID_REVOKED`, `APP_ID_SUSPENDED`, and `SERVICE_UNAVAILABLE` remain decode-compatible Rust variants but are reserved; `ErrorCode::NON_EMITTED` exposes that compatibility set
  to Rust consumers and code generators. Clients should handle `RECONNECTION_TOKEN_INVALID`, `MISSING_APP_ID`, HTTP 503, or `SERVER_DRAINING` for the corresponding shipped
  behavior.
- Update `lru` to 0.18.2 for its upstream `pop` panic-safety fix. Signal Fish uses that operation while expiring coordination deduplication entries.
- Return the durable-detach retry that a rejected reconnect took over (issue #297). A reconnect removes the queued retry for the membership it is claiming — maintenance must not
  delete a row the reconnect is about to make live — but only re-queued one when the attempt had restored the membership itself. A reconnect against a row that survived a failed
  disconnect removal restores nothing, so any later failure (the second room read, `reassign_connection`, or an undeliverable `Reconnected` baseline) erased the marker and left the
  phantom row holding a seat in every capacity check: genuine joiners were told `ROOM_FULL` and the room never looked empty to cleanup, for the remainder of the reconnection
  window. The uncommitted durable state is now one value that every rejection path unwinds, and the retry is handed back with the application-claim rollback provenance it started
  with.
- Answer a rejected `JoinAsSpectator` with `SpectatorJoinFailed` (issue #298). The message was documented in `docs/protocol.md` and declared in the AsyncAPI document but had no
  emitter: every failure produced a generic `Error` instead, so a client awaiting the documented
  `SpectatorJoined | SpectatorJoinFailed` pair — the same contract `JoinRoom`
  has with `RoomJoined` / `RoomJoinFailed` — waited out its own timeout. The
  reason and `error_code` are the values the `Error` frame carried; a client
  that only handles `Error` for this case must now handle
  `SpectatorJoinFailed`. `docs/concepts/spectator-mode.md`, which described the
  `Error` shape, now matches.
- Report the documented cause of an `AuthorityRequest` denial (issue #298). `AUTHORITY_CONFLICT` and `AUTHORITY_NOT_SUPPORTED` are specified in `docs/concepts/authority.md`,
  `docs/reference/error-codes.md`, and the AsyncAPI document, but the storage layer returned refusals as an untyped string and the single coordinator mapping site flattened every
  one to `AUTHORITY_DENIED`. A client that lost a race was told it lacked permission — and `authority.md` has clients disable host migration on that code — while a client in a room
  created with `supports_authority: false` was told the same and could retry forever. Denials that are genuinely neither (not a member, releasing a role you do not hold) keep
  `AUTHORITY_DENIED`, a room that disappeared during the transition reports `ROOM_NOT_FOUND`, and a storage fault keeps `STORAGE_ERROR`. Granted responses retain the frozen v2
  `reason: null` field; the protocol guide and canonical sample now show that exact shape. No wire schema changed: all five codes already existed. **Breaking (Rust API):**
  `GameDatabase::request_room_authority` and `RoomOperationCoordinatorTrait::handle_authority_request` return `AuthorityOutcome` instead of `(bool, Option<String>)`; use
  `AuthorityOutcome::granted()` and `AuthorityOutcome::denial()`.
- Keep a member that reconnects into a running game marked ready. Removal prunes the departing id from a finalized room's ready list, so the restored membership carries the only
  surviving evidence that it started the game — and readiness cannot be re-established by hand, because a finalized room rejects `PlayerReady`.
- Report the right readiness in every room snapshot. Readiness lives in the coordinator while a room is open and moves into the room record at finalization, so reading either
  source alone is wrong half the time: `SpectatorJoined` read the record and showed an all-unready lobby however ready the members were (and spectators receive no lobby broadcast
  that could correct it), while `RoomJoined` and `Reconnected` read the coordinator and showed an all-unready game after it started. All three now select by lobby state.
- Deliver `Latest` game data that is superseded faster than the configured outbound `batch_interval`. A superseding value continues its key's pendency instead of restarting the
  coalesce window, so a key updated every 8 ms against a 16 ms interval now reaches the socket about once per coalesce window (a release, the next update reopening the window, and
  that window elapsing); previously such a key delivered no data at all — indefinitely — while still spending one `DeliveryReport` frame per update. Only deployments with
  `websocket.enable_batching` enabled were affected.
- Drop a buffered `AuthorityChanged` from a reconnecting member's `missed_events` when the `Reconnected` snapshot already supersedes it, so the frame cannot assert both "you are
  the authority" and "authority is vacant".
- Announce the authority cleared by a departure. When the authority player leaves or disconnects, every remaining member now receives `AuthorityChanged` with `authority_player:
  null`, ordered after the `PlayerLeft` that explains it and never before it. `docs/concepts/authority.md` specified this for the disconnect case and now covers `LeaveRoom` and the
  ordering as well. A member reconnecting across the change is told the holder as it stands on return. Without it a client following the documented host-migration flow never
  learned the role was vacant.
- Keep the stored `is_authority` flag equal to the room's `authority_player`. A reconnecting member's pre-disconnect snapshot is no longer restored verbatim, so a room whose
  authority was claimed by a successor while the original was away can no longer report two authorities in `RoomJoined`, `Reconnected`, and `GameStarting` payloads.
- Start a rejoining member unready. Readiness belongs to a membership, so leaving and joining the same room again no longer restores the previous ready state — which had inverted
  that member's next `PlayerReady` toggle and let the remaining members reach `all_ready` (and `StartGame`) without them.
- Stop issuing TURN credentials to a recipient that cannot join the session. A `SessionPlan` for a member that never negotiated the session's topology and transport already carries
  an empty peer list and the relay fallback; it now carries no ICE servers either, since there is nothing for that member to gather against. The `RoomJoined` pre-gather surface
  still mints against the game's _desired_ topology, the only information available before a session exists, so a member eligible there can still receive a credential this seam
  later withholds.
- Fence a closing connection whose undeliverable payload was counted but whose exact range never reached the pending delivery report, which can happen when that report is full and
  the write that would drain it is cancelled. Teardown now abandons the frames behind the omission instead of flushing past a hole no report describes.
- Count every TURN credential issued by a finalized-room join in `turn_credentials_issued`, including incumbent refreshes when the joiner is a v2 client or the join forces a host
  re-plan. The reconnect and host-failover paths already counted theirs unconditionally, so TURN capacity planning systematically undercounted rooms with mixed-version members or
  host churn.
- Prevent a classified outbound queue from falsely closing a progressing recipient with `4002 slow_consumer` when capacity became and remained available before the configured
  deadline but the waiting producer was not scheduled again until after it. Capacity first available at or after the deadline remains expired. The H14 mixed-encoding experiment now
  also bounds both proxy receive windows so its equal 32 KiB/s comparison cannot depend on host TCP autotuning (issue #290).
- Make automatic room creation reliably return an unoccupied, joinable code (issues #283 and #284). Invalid length/prefix combinations now fail at startup, and a generated-code
  collision is retried with up to eight independently generated candidates instead of joining the existing room or rejecting the creation. Explicit room-code join/create behavior
  is unchanged.
- Make an unreachable TURN allocation self-describing in the native reference client and its interoperability lane (issue #276). The client now reports the complete resolved ICE
  bind set on every pairing — bound addresses, which came from interface enumeration, and which the routing probe added — instead of reporting only the union's additions, so a run
  where the probe contributed nothing is no longer indistinguishable from one where it never ran. An ICE server that does not resolve or does not route is a warning rather than a
  debug line. The lane also captures the host's own view of the TURN network (`ip route get`, addresses, routes, and the Docker bridge's link state) into its failure artifacts,
  because whether the expected source address existed and whether its device was carrier-up cannot be recovered from a client log after the fact. Those diagnostics falsified the
  recorded cause on their first failing run: the bind set already contained the bridge's routable source and the bridge was carrier-up, so the missing datagrams are a property of
  the path, not of the client's address selection. The lane therefore now measures that path itself — a STUN Binding request from the host over the same connected-socket source the
  client picks — and waits, bounded, for an answer before handing the run to the clients, instead of reporting an unreachable coturn as a thirty-second `no candidate pairs` ICE
  failure.
- Stop a closing connection from writing the queue that sits behind a socket write abandoned in flight (issue #274). The live writer runs inside the close `select!`, so a close
  request cancels it wherever it is — including while a socket write owns one queued payload. That payload's wire position is then unknown, yet the graceful teardown kept draining
  everything queued behind it, which is how a recipient could observe a delivered sequence skipping one no `DeliveryReport` ever described (`expected 90, got 91` on the `Nextest
  (macos-latest)` lane). The remainder is now abandoned and counted instead: truncation at close is always legal, a hole never is. Loud slow-consumer teardown already abandoned its
  queue and is unchanged.
- Bind the kernel's own source address for every configured STUN/TURN server in the native reference client, alongside the enumerated interface addresses (issue #276). Interface
  enumeration reports only interfaces whose operational status is _up_, while reachability is a property of the routing table: a Docker bridge that is momentarily carrier-down —
  reproduced here as `NO-CARRIER ... state DOWN` on an `--internal` network — is invisible to enumeration while remaining the only address that network accepts. webrtc 0.20 starts
  a binding request or allocation from _every_ bound socket, so when none of them routes to the server the session gathers no relay candidate at all, and under
  `--ice-transport-policy relay` no candidate whatsoever, which is how the TURN interoperability lane failed intermittently with only "no candidate pairs" as evidence. The source
  address is obtained by `connect()`ing an unbound UDP socket, which performs the route lookup without sending a packet; the two sets are unioned and filtered by the same rule, so
  a routing answer can never widen `--ip-family`, and `--cripple-ice` is exempt.
- Preserve deterministic `--cripple-ice` fallback on webrtc-rs 0.20 by keeping offer/answer and gathering lifecycles live while preventing both local and SDP-embedded remote
  candidates from forming an ICE pair.
- Make the WebRTC loss-recovery proof observable: after fault lift, every pair is rebuilt through the bounded PairRetry protocol, every peer must complete its exact reliable
  exchange on that clean generation, and only then does the harness release the exact unreliable exchange.
- Hold late-join WebRTC clients at a shared success barrier and compare each peer-status fan-out against its reporter's exact pre-teardown transition sequence, avoiding
  autonomous-exit races without weakening the oracle.
- Fix the codegen-facing AsyncAPI accountability envelopes (issue #261). Room snapshots, relayed game data, lifecycle watermarks, and reconnect replay now expose closed
  protocol-v2/protocol-v3 wire unions that reject impossible mixed or partial shapes while preserving the frozen protocol-v2 wire.
- Fix protocol-v3 peer transport health after room changes (issue #260). The first `TransportStatus` report in each seated membership now fans out even when it matches prior room
  or spectator state. Spectator entry and leave also reset deduplication so the next accepted report is counted again, but remain roomless and do not fan out; same-generation
  duplicates stay suppressed and protocol-v2 bytes unchanged.
- Reject clients whose declared protocol maximum is below the deployment minimum instead of silently upgrading them (issue #257). The authentication response now uses
  `UNSUPPORTED_PROTOCOL_VERSION`, including auth-disabled connections whose endpoint default is incompatible with a v3-only server.
- Keep rooms protected from garbage collection while a reconnect claim is in flight, even when the original reconnect window expires during restoration (issue #257).
- Detect required WebRTC data-channel close and error events in both reference clients (issue #257). A lost channel now tears down the unusable peer link, reports the transport
  disconnected, and engages the live WebSocket relay fallback even if the peer connection itself still says `connected`.
- Correct the protocol-v3 AsyncAPI and canonical samples (issue #257). Connection metadata and session plans now expose exact legal schema unions, nullable authority fields match
  their actual wire shape, and v3 room snapshots always pair `epoch` with the recipient-visible `seq` baseline.
- Fix `host + direct` plans that advertised an unusable peer-to-peer upgrade (issue #251). Direct selection now requires an endpoint-ready host, skips an authority that cannot
  anchor the connection, and carries the validated host and port in every authoritative v3 `SessionPlan`; reconnect and failover revalidate the replacement host, while the relay
  floor remains available. The endpoint remains self-declared and retains the legacy exposure boundary: room snapshots can reveal it to v2/v3 players and spectators, so it is not
  an authenticated identity or v3-only privacy boundary. Both reference clients now explicitly reject Direct execution they do not implement, report the failed transport, and
  engage that relay fallback.
- Enforce configured application room ownership and quotas (issue #249). Authenticated apps can no longer join, spectate, or reconnect into another app's persisted room; legacy
  unowned rooms are claimed only by a successful seated admission. `max_rooms` now applies atomically across game names and `max_players_per_room` caps creation and future seats
  without ejecting existing players. Auth-disabled rooms remain unowned, and ownership errors use the non-enumerating `ROOM_NOT_FOUND` response.
- Keep retry sleeps within the configured maximum after jitter is applied (issue #205). Persistent in-memory lock contention can no longer turn the default 5-second maximum into a
  6-second sleep; sub-millisecond precision is preserved and extreme duration/factor combinations saturate safely.
- Make GitHub Release retries work after the default branch's workflow files advance. The release job now publishes the already-verified immutable tag without redundantly passing
  its historical source as `target_commitish`, skips identity mutation when the Release already exists, and retries SBOM or binary attachments through asset-only uploads. This
  avoids a workflow-write permission that `GITHUB_TOKEN` cannot receive. Registry retry validation also recognizes Cargo's canonical clean VCS metadata, where the `dirty` field is
  omitted, while still rejecting dirty or source-mismatched packages. Existing Releases must also retain the expected public state, exact notes, source revision, and image digest
  before any SBOM or binary asset is replaced. Asset uploads also name the repository explicitly, so split-checkout publication jobs never depend on an ambient Git worktree for
  repository discovery.
- Keep spectator-occupied rooms alive during garbage collection (issue #241). Spectator-only rooms now use the inactive-room timeout, spectator join, detach, and live connection
  traffic refresh room activity, and the normal empty-room timeout begins only after the final spectator leaves. Inactive cleanup also reconciles any removed room with the
  process-local spectator role during maintenance so the client can join again.

### Removed

- Removed the unused zero-copy serialization surface and the `rkyv` dependency (issue #296). `broadcast` and `rkyv_utils` were public modules that no production path called, and
  their advertised optimization could not work: `BroadcastMessage::get_or_serialize_rkyv`, `PreSerializedMessage::from_rkyv`, and `PreSerializedMessage::get_rkyv_bytes` returned
  `RkyvSerializeError::NotImplemented` unconditionally, and every crate doctest demonstrating them was `ignore`d. The `rkyv` derives on the protocol types were likewise never used
  to archive anything. Dropping them removes 11 crates from the shipped graph — `rkyv`, `rkyv_derive`, `bytecheck`, `bytecheck_derive`, `munge`, `munge_macro`, `ptr_meta`,
  `ptr_meta_derive`, `rancor`, `rend`, `simdutf8` — roughly 44,000 lines carrying ~1,347 `unsafe` occurrences, in a project that denies `unsafe_code` in every one of its own
  manifests. The direct `smallvec` dependency and its mock-only performance suite are removed too: `broadcast` held the only production small-vector player list, while that suite
  only characterized locally invented wrappers and third-party primitives, not a remaining Signal Fish path. **Breaking (Rust API):** the `broadcast` and `rkyv_utils` modules and
  the rkyv trait implementations on protocol types are gone, so the next release is at least `0.6.0`. No wire behavior changes: the `GameDataEncoding::Rkyv` wire token is a
  reserved/internal encoding the server relays opaquely and is pure serde, so it — and the browser client's `BinaryGameDataEncoding` union — are unaffected.

### Security

- Define the WebSocket application boundary as a public app-ID allowlist, not client authentication (issue #250). Canonical config is now `security.enforce_app_id_allowlist` plus
  `security.allowed_apps`; legacy `require_websocket_auth` / `authorized_apps` input remains accepted. Deprecated `app_secret` input is discarded and never retained or emitted.
  Ambiguous mixed-name sources fail closed, documented config precedence is enforced, and duplicate public IDs are rejected instead of using the last entry's limits. **Breaking
  (Rust API):** `SecurityConfig.require_websocket_auth`, `SecurityConfig.authorized_apps`, `ServerConfig.auth_enabled`, `AppAuthEntry`, `AuthMiddleware`, `AppInfo`,
  credential-validation methods, and `AuthError::InvalidCredentials` plus the public `*_app_info` helpers are replaced by the corresponding public-ID allowlist fields,
  `AppRegistrationEntry`, `AppIdAllowlist`, `AppContext`, `resolve_app_id`, and `*_app_context`; `AppIdAllowlist::new` now returns `Result` so duplicate IDs cannot construct an
  ambiguous policy. Frozen v2/v3 `Authenticate` wire bytes are unchanged.
- Prevent first-party production panic paths in the server and native reference client (issue #255). Invalid queue and host invariants fail closed, oversized
  batch/replay/serialization inputs are bounded or rejected, and runtime-less task starts return errors. The fail-closed repository gate covers both Cargo graphs, first-party
  unsafe Rust remains forbidden, Miri is gating, and AddressSanitizer covers both root and native libraries.

## [0.5.2] - 2026-07-31

### Added

- Enforce the no-unsafe property that the server and its reference clients already held by habit: every package manifest now declares an explicit `unsafe_code` lint policy
  (`forbid`, or `deny` for the Godot fixture that needs one `unsafe impl ExtensionLibrary` marker), and a git-discovery policy test fails when a package omits it (issue #205).

### Changed

- Install `rust-analyzer` with the pinned developer toolchain so VS Code's Rust extension works in compatible local and devcontainer environments without a separate component
  bootstrap.
- Replace permanently-zero minute/hour/day/reset/cache rate-limit telemetry with production-wired rejection counters for authentication, room creation, join attempts, signaling,
  and detailed signaling errors. The aggregate `signal_fish_rate_limit_rejections_total` remains stable and equals the sum of those five sources; the removed Prometheus series and
  JSON snapshot / dashboard fields were never connected to enforcement. The corresponding public `ServerMetrics` fields, `RateLimitWindow`, and dead record/cache methods are also
  removed, making this a Rust library API change.
- Remove the unused `AuthMaintenanceConfig`, root `Config.auth` field, and `EnhancedGameServer::new` argument. The three documented `auth.rate_limit_cache_*` settings never
  affected the bounded in-memory per-app limiter; legacy JSON and environment keys remain tolerated and ignored, while `--print-config` no longer advertises them. This is a Rust
  library API change.
- Correct the `max_signal_errors` contract: it budgets detailed rejected-signal responses before the server substitutes a generic rate-limit error; it does not stop validation,
  drop subsequent attempts, or disconnect the client.
- Keep the standalone native reference client and fuzz dependency graphs current and reproducible (issue #225). Dependabot now monitors both packages, the fuzz application commits
  a Rust 1.89-compatible lockfile, and every standalone update job that traverses the server path dependency must inherit all measured root version holds. Stable, nightly,
  cargo-deny, and scheduled cargo-audit gates now cover the root, native, and fuzz graphs; live policy tests also keep native banned-crate/source rules aligned while allowing only
  a narrower graph-specific license set.
- Define the server's single-home consistency and durability contract (issues #206 and #210): successful operations commit to one process's memory, reconnect restores current
  control state but never missed gameplay payloads, and drain or process loss requires clients to rebuild the room. Define the additional disconnect/outage exposure as the old
  queue tail plus every dequeued-but-client-unobserved pipeline frame plus traffic accepted while absent. Machine-check its conditional burst/rate/window ceiling without counting
  already-accounted delivery-class omissions or inventing a numeric guarantee from defaults that impose no room-wide gameplay admission bound.
- Reduce steady-state relay fan-out allocation operations by pre-sizing the recipient snapshot from room membership and reserving async wait machinery for recipients that are
  actually backpressured (issues #207 and #211). Current 2-, 8-, and 16-player fan-outs use 3, 4, and 4 allocation operations instead of 6, 7, and 7, while allocated bytes fall by
  61–86% and the classified per-recipient queue remains allocation-free. Exact delivery, concurrent slow-recipient waits, configured grace deadlines, and wire behavior are
  unchanged.
- Reduce repeated socket serialization for relayed game data by sharing each exact v2/v3 text, binary, or mixed-format wire frame among compatible room recipients (issue #222). At
  16 players, measured relay time improves by 30.5% for JSON, 12.6% for MessagePack binary, and 25.9% for mixed MessagePack-to-JSON traffic; allocation operations per relay fall
  from 81 to 12, 111 to 14, and 159 to 40 respectively. One-recipient performance and all emitted wire bytes remain unchanged.
- Count the teardown's final delivery report as its own registered close-write step, so `REGISTERED_SHUTDOWN_CLOSE_WRITE_STEPS` is 4 and the derived
  `registered_connection_shutdown_settle_timeout()` (and the binary's graceful shutdown budget) still covers the whole sequence. A wedged socket can therefore take one more
  `CONNECTION_CLOSE_WRITE_TIMEOUT` (1 s) to reclaim; a healthy one is unaffected.
- Require every workflow `apt-get update` to first drop the Azure CLI and Microsoft prod source lists, enforced by a sweep test over all workflows. Those mirrors periodically break
  `apt-get update` on GitHub runners; five call sites already did this by convention and a sixth did not.
- Symbolize AddressSanitizer/LeakSanitizer reports by locating the runner's `llvm-symbolizer` (rustup's `llvm-tools` component does not ship one). The lookup is best-effort and the
  diagnostic step now states whether symbolization was active, so an unsymbolized report is self-describing rather than an undiagnosable stack of raw addresses.
- Bump the pinned GitHub Actions group (`actions/checkout` 7.0.1, `taiki-e/install-action` 2.85.4, `docker/login-action` 4.6.0, `mozilla-actions/sccache-action` 0.0.11, and
  `actions/upload-artifact`), carrying Dependabot #202 and #215 forward.
- Refresh the compatible dependency set (Tokio 1.53.1, serde 1.0.229, futures 0.3.33, clap 4.6.4, hdrhistogram 7.6.0 and others), including a coherent native-reference-client
  upgrade of the complete webrtc-rs family from 0.17.1 to 0.17.2. The `tokio-tungstenite` 0.30, `serial_test` 4.0, `base64` 0.23, and `syn` 3.0 declarations proposed alongside them
  are deliberately not taken: the first duplicates the Tungstenite stack Axum still pins to 0.29, the second requires rustc 1.93.1 against a 1.89.0 MSRV, the third adds a second
  `base64` used by nothing but this crate, and the fourth removes `syn::Arm::guard` without deduplicating anything. The locked graph keeps exactly one WebSocket and one base64
  implementation. Dependabot #214 re-proposes all four; each rejection was re-measured against the current graph rather than carried forward on the earlier note — the PR's own
  lockfile adds `tokio-tungstenite`/`tungstenite` 0.30 beside the 0.29 pair axum still requires and a second `base64`, `serial_test` 4.0.1 declares `rust-version = 1.93.1`, and
  compiling against `syn` 3.0 fails with `no field 'guard' on type '&Arm'` while syn 2 stays in the graph for `bytecheck_derive`, `derive_more-impl`, and `educe` regardless.
  Dependabot now holds those exact incompatible major/minor lines instead of reopening the same measured rejection while security advisory scanning remains active.

### Fixed

- Make release preparation include every tracked standalone Cargo graph that uses the local server package, while ignoring same-named registry packages. Patch, minor, and major
  preparation now resolve every graph, restore all release files after a failed postflight, and safely resume only while a matching release branch and pull-request head remain at
  the verified commit.
- Make room creation atomically require both its creation and shared join budgets, preventing partial accounting and `u32` overflow. Direct-library zero windows can no longer
  disable enforcement, cleanup duration arithmetic saturates, cleanup tasks no longer retain dropped limiters, expired debug stats are truthful without moving enforcement windows,
  and live subsecond retry durations round up instead of reporting zero seconds.
- Enforce WebSocket I/O deadlines as exclusive boundaries (issue #233). Selected outbound and server Ping writes are accepted only when the server observes completion strictly
  before the deadline. Authentication and authenticated-idle input are likewise accepted only when the server observes receipt strictly before the deadline; readiness at or after
  it cannot revive expired work. Existing `4002 slow_consumer`, `4003 activity_timeout`, `4001 auth_timeout`, and `4004 idle_timeout` attribution remains unchanged, and an
  already-requested connection close retains precedence.
- Keep every control-message capacity wait bounded by the configured slow-consumer grace. Queue capacity that returns at or after the deadline can no longer revive an expired
  room-join/reconnect baseline, lifecycle notification, session plan, replan, or room transaction. Otherwise-live, still-eligible recipients whose timeout initiates closure now
  follow the documented `4002 slow_consumer` path.
- Fix false `4003 activity_timeout` disconnects for bandwidth-constrained recipients that are still draining application traffic (issue #217). Successful outbound application
  writes now supersede redundant WebSocket Pong deadlines while the Ping is still sent to refresh read-only clients; bounded queue sojourn and socket writes continue to close a
  genuinely stalled or reliably oversubscribed recipient with `4002 slow_consumer`.
- Make `server.ping_timeout = 0` actually disable the inbound-activity reaper as documented instead of expiring every registered client on the next cleanup sweep.
- Keep protocol-v3 delivery counters tied to frames successfully written and flushed to the recipient socket (issue #218). Cancelling or failing a queued `DeliveryReport` send no
  longer advances the counter frontier used by the teardown's final unsupported-format report, so that final report cannot inherit counters from a frame whose socket send/flush
  never completed.
- Stop unsupported-format accountability from evicting the recipient it exists to protect (issue #212). A binary payload that a peer's negotiated encoding cannot represent was
  reported with one `DeliveryReport` frame per omitted message, so a JSON peer in a MessagePack room paid **5.4x** the wire bytes of the compact frames its room-mates received
  (2,096,502 against 389,618 bytes for a 5,000-message burst). Under an equal 32 KiB/s bandwidth fault that difference is the difference between surviving and being disconnected as
  a slow consumer: the weaker peer was evicted after 703 of 5,000 messages while the compatible peer was unaffected. Consecutive omissions from one sender and delivery class now
  coalesce into one exact range under the same merge rule the queue already applied to its own gap reports, written before the next delivered frame, with the rate-limited advisory,
  immediately after a queued report, at most one second after the first omission when the recipient is otherwise idle, or after the teardown drain. The ranges are retired only once
  the frame is on the wire, so a write cancelled by the connection's close signal re-reports them instead of losing a whole coalesced burst. The same burst now costs 2,218 bytes in
  four reports (0.01x) with all 5,000 sequences still accounted for exactly, and the experiment passes under the single-core contention that reproduced the CI failure. Wire-visible
  for protocol v3 only: reports may now carry several `unsupported_format` ranges, which the documented "union of ranges covers every missing sequence" contract already required
  clients to handle. Both in-repo reference clients validated the old shape (`from_seq == to_seq` and a single gap per report) and would have rejected the server's own frames as
  accountability violations; they now validate the ranges, with tests proving a coalesced range is accepted only when the counters move by exactly the sequences it names. The
  **published** `signal-fish-client` 0.9.0 carries the same over-strict check and needs the same change (`signal-fish-client-rust` issue #81): `docs/protocol.md` has never promised
  a shape for these reports — it requires clients to authorize a hole from the union of ranges, and `DeliveryGap` is defined as an inclusive range — so the server now emits what
  the documented contract always allowed. Until a client release ships, a 0.9.0 client reports an accountability violation instead of recording the gap, and only on the error path
  that produces these reports at all: a convertible payload is still delivered as a JSON fallback with no report, so this needs an unrepresentable (reserved/`rkyv`) or malformed
  payload to trigger.
- Make the chaos proxy's bandwidth fault rate-accurate. Pacing slept a fixed interval per chunk, so the pump's own read/write/scheduling latency was added to every period and the
  achieved rate drifted below nominal under load — a "32 KiB/s" link delivered measurably less on a busy machine. Chunks are now released against a virtual clock with catch-up
  credit capped at one period, so a late iteration is absorbed rather than compounding and a long stall cannot burst. This does not resolve the pre-existing H14 slow-consumer flake
  tracked in issue #212; that experiment's assertion now reports its counters, elapsed time, and the server's own message instead of a bare code mismatch.
- Repair the load-test suite, which was measuring nothing. Every cell built a room code of the wrong length (10, 8, or 7 characters against the server's required 6), and
  `handle_join_room` reports a rejected join only by leaving the player roomless. The two throughput cells therefore recorded 0% success and had been excluded from CI as
  "known-broken" against an incorrect diagnosis, while the nightly latency cell passed while broadcasting into empty rooms. Codes now come from one checked helper, the room ceiling
  is sized for the cells that need it, and the cells assert that players actually entered a room. All three run in the nightly load lane (issue #207).
- Restore the weekly Firefox cell of the Fortress/Godot no-thread WASM interoperability gate, which had failed on every run since it was added. Two causes: Firefox's blocklist
  refuses a WebGL context without an accelerated adapter (`webgl.force-enabled`), and — unlike Chromium, which carries SwiftShader — Firefox has no software fallback of its own, so
  even headless it needs an X display to resolve a Mesa GL driver. The runner script now runs the Firefox harness under `xvfb-run`; the workflow additionally pins the Mesa/EGL
  packages as defensive hardening. Both browsers are probed for a WebGL2 context before the export loads, so the failure is reported with the browser's own reason, and a bounded
  wait for a page global now reports the page's captured errors instead of a bare timeout.

## [0.5.1] - 2026-07-24

### Changed

- Repackage the repository's AI-agent guidance as portable Agent Skills with discoverable metadata, colocated references and scripts, a generated catalog, and structural
  validation. Update every workflow, hook, test, and document that consumes the skill library to use the new layout.
- Native reference clients can now coordinate bounded rebuilds of an incomplete WebRTC pair before the P2P deadline, allowing homogeneous clients to recover when packet loss leaves
  ICE connected but the SCTP data-channel handshake stalled.
- Refresh the compatible runtime, TLS, parser, and test-tool dependency set while keeping Axum and the WebSocket test client on one aligned Tungstenite version. Remove the
  redundant production declaration of the test-only `tokio-tungstenite` client. Restore the local full supply-chain audit on current cargo-deny by passing its global feature option
  before the `check` subcommand.
- Extend the exact-release Fortress/Godot no-thread WASM interoperability gate with a weekly Firefox cell. Pull requests retain the deterministic Chromium gate, while the scheduled
  run applies the same healthy released-client and expected-busted negative-control oracles to a separately attested Firefox process pair.
- Complete the H6 reconnect-race falsification matrix with a deterministic, test-only teardown gate. The gate proves a reconnect rejected as `PlayerAlreadyConnected` after its
  record is armed does not consume the token, and that the same token succeeds as soon as the old connection is removed.
- Advance the Fortress/Godot no-thread WASM acceptance gate to the exact crates.io releases `signal-fish-client` 0.9.0 and `signal-fish-client-godot` 0.9.0. The primary two-browser
  cell now requires every P13 health invariant to pass, while the one-admission-per-callback negative control must remain explicitly `BUSTED`.

### Fixed

- Disable Nagle's algorithm (`TCP_NODELAY`) on every accepted WebSocket socket, on both the plain and TLS serve paths, so small bidirectional relay frames are no longer stalled
  ~40-90 ms by the Nagle x delayed-ACK interaction on loopback (#197). The plain `axum::serve` path and the integration-test harness share one `bind_serve_listener` seam, and the
  TLS stack uses a matching `ConfiguredAcceptor`, so tests and production configure accepted sockets identically.
- Stop the outbound batch timer from adding a per-hop frame of latency to real-time relay traffic (#198). Batching is now opt-in (`websocket.enable_batching` defaults to `false`),
  and even when enabled only `latest` game data waits to coalesce same-key values — `reliable`, `volatile`, and control frames are released immediately. Integration testing
  measured round-trip latency fall from ~46 ms to ~12-20 ms; throughput deployments retain batching by opting in.

## [0.5.0] - 2026-07-18

### Fixed

- Make release publication retry-safe by deriving the manual version from the reviewed default-branch source, reusing only matching immutable annotated tags, validating crates.io
  state before tag and container mutation, keeping registry probes outside the checkout, and enforcing a clean source tree immediately before `cargo publish`.

## [0.4.1] - 2026-07-18

### Added

- Add a manual **Prepare Release** workflow with a `patch` / `minor` / `major` dropdown and optional dry run. It deterministically bumps the root crate and path-package lockfiles,
  synchronizes public version references, cuts the dated Keep a Changelog section and comparison links, validates the prepared tree, and opens a `release/vX.Y.Z` pull request using
  an installation token so normal PR CI runs. The existing **Release - Publish Crate** workflow remains the reviewed second phase and publishes crates.io, the canonical annotated
  GitHub release/tag, verified GHCR images, SBOM, and platform archives.
- Add the browser completion cell for the Fortress Rollback issue-242 gate. The exact released Fortress 0.10.0 and Signal Fish Rust client 0.8.0 graph now runs inside two
  independent Godot 4.5 no-thread WASM exports in Chromium, exercising one poll per real Rust game callback and reporting exact cross-peer relay ledgers. The released graph
  produces complete reports at confirmed frame 607 as `BUSTED`: although the adapter admits multiple messages per callback, the client completes about one send per callback and
  misses the healthy throughput, callback-cadence, wait, stall, queue-age, and wall-time gates. CI requires a complete 600-frame characterization with no unrelated failure,
  alongside an expected-busted one-admission control, and P13 remains open. This result is Chromium-specific and does not generalize to every browser.
- Add a pinned Fortress Rollback issue-242 interoperability gate. Two real game processes use `fortress-rollback` 0.10.0 and the released Signal Fish Rust client 0.8.0 to advance
  600 confirmed frames through a server built from the current checkout. CI now rejects relay stalls, wait recommendations, loss, overflow, excessive rollback/confirmation lag, low
  throughput, incomplete sends, old queued frames, or mismatched state checksums.
- Add an opt-in delivery trace-refinement pilot for the reliable v2 FIFO. Feature-gated per-connection JSONL capture now replays producer, writer, queue-close, and finalization
  transitions against TLA+, rejects unsupported projections and mismatched write phases, and retains deterministic nightly evidence. The feature is inert in default builds and does
  not change the public protocol or normal runtime behavior.
- Add data-backed relay-floor sizing guidance for fan-out bandwidth, queue-fill and fail-loud timing, batching latency, and directional partitions. A nightly exact-ledger 16-player
  rate sweep reports the GitHub runner's achieved ingress, delivery throughput, latency quantiles, backpressure, and RSS so operators can compare their own deployment benchmark
  without treating CI hardware as a portable capacity guarantee.
- Document bidirectional WebSocket liveness under symmetric and one-way partitions. The client and operator guides now distinguish reliable-delivery close `4002 slow_consumer` from
  transport-liveness close `4003 activity_timeout`, describe the default protocol-Ping detection bound, and require clients to reconnect instead of treating one-way progress as a
  healthy connection. Real-socket fault experiments pin both close mechanisms and prove room relay recovery after each eviction.
- Add a harness-only native reference-client success barrier and a nightly 16-player WebRTC mesh experiment. The client can emit `success_criteria_met` and remain connected until a
  release file appears, allowing the experiment to prove the simultaneous 120-edge graph, exact reliable/unreliable channel ledgers, relay-floor delivery, and production 600-signal
  budget without teardown races. The barrier waits for every current peer connection's terminal ICE-gathering marker before freezing the signal ledger. Normal client exit behavior
  is unchanged when the new flag is omitted, the soft run deadline does not break an active barrier hold, and a release observed after that deadline still honors the post-success
  linger. Held clients sleep until that linger expires instead of spinning on an elapsed soft deadline, and the nightly harness keeps explicit watchdog headroom for its barrier
  assertions before coordinated release. Once success is reported, the release hold remains authoritative even if criteria temporarily regress; criteria are revalidated after
  release. Release-file metadata polling runs off the async networking executor. Hard-watchdog diagnostics name the exact release path. Release-path metadata errors fail
  immediately with the underlying I/O diagnostic instead of masquerading as an absent file. The same nightly suite now includes a 16-player partial-partition variant: one
  deterministically ICE-crippled client must fall back exactly once while the other fifteen preserve their exact 105-edge WebRTC submesh, and all sixteen preserve the complete
  WebSocket relay-floor ledger. Terminal peer-connection generations count as signal-settled for the harness barrier because they can emit no later ICE candidates; live generations
  still require their end-of-gathering marker. The same held real-process harness now covers the complete clean `{mesh, host} x {2, 8, 16}` topology/size grid with exact plan,
  signaling, channel, room-wide transport-status, and relay-floor ledgers. The signal budget guard accounts for the accepted `TransportStatus` report that shares the 600-message
  control-plane bucket with WebRTC signals. Four additional `{mesh, host} x {2, 8}` cells form every planned pair under verified 1% loopback packet loss, then lift the fault before
  releasing the exact channel exchange. The native client's new harness-only exchange release file emits `exchange_ready` after pair formation and ICE gathering; ordinary exchange
  behavior remains unchanged when the flag is omitted. Loss cells use a harness-only `--disable-mdns` mode so netem faults unicast ICE rather than the local candidate-discovery
  control plane; normal mDNS candidate privacy is unchanged. A final N=3 pairwise partition cell reciprocally drops ICE candidates on exactly one planned edge, proves the other two
  WebRTC edges and the all-to-all WebSocket relay floor remain complete, and records every injected drop in the client's JSONL event stream. Normal candidate handling is unchanged
  unless a harness-only fault flag is supplied.
- Add canonical release identity across the annotated Git tag, crates.io, GitHub Release, and multi-architecture GHCR image. Manual releases now invoke container publication
  directly, publish matching `vX.Y.Z`, `X.Y.Z`, and immutable full-revision `sha-<40-character-commit>` tags from one verified digest, record that digest and source revision in the
  Release notes, fail closed on identity drift, and support safe retry completion plus tagged historical backfills.
- Document the single-instance deployment contract and prove its unsupported multi-process failure modes with a nightly two-binary H5 experiment. Startup logs now state that
  room/reconnect state is in-memory, room affinity is required, and session handoff is unavailable. The scaling/deployment docs no longer imply that generic sticky sessions provide
  horizontal safety. Run-mode, pre-deployment, configuration, API, and metrics descriptions now consistently identify shipped coordination as process-local and remote coordination
  as a future extension seam. Added ADR-0006 for the completed protocol-v3 delivery-reliability revision (delivery classes, epoch, reconnect watermarks, drain, and WebSocket
  pings), including the rejected/deferred feature cut list.

### Fixed

- Make historical GHCR backfills load publication helpers from the exact workflow revision while building only the tagged source checkout. Releases that predate the helper scripts
  no longer fail before the container build, and current workflow tooling cannot alter the historical build context.
- Fixed negotiated lossy delivery under a slow-but-draining TCP downstream. A bounded, configurable TCP send buffer (`websocket.socket_send_buffer_bytes`, default 65536; `0`
  restores the platform default) prevents megabytes of data already accepted by the kernel from burying later WebSocket Pings and exact `DeliveryReport` frames. Writer sojourn
  deadlines are now class-aware: reliable traffic retains its oldest reliable queue-plus-write ceiling, control traffic owns its enqueue deadline, and latest/volatile traffic gets
  a bounded write-progress deadline without inheriting unrelated queue age. The same progress deadline now covers exact reports for deterministic writer-discovered format failures:
  those payloads have already reached an accounted unsupported terminal outcome and no longer inherit the age of unresolved reliable data. Valid cross-encoding fallbacks reuse the
  preflight decode rather than parsing the payload twice. The nightly 256-kbps asymmetric experiment now keeps a 90-KiB/s volatile stream connected for 60 seconds with production
  Pings enabled and every observed sequence gap covered by a causally prior exact report; reliable traffic still fails loudly with `4002 slow_consumer` and reconnects with rotated
  wire tokens. Registered shutdown waiting also includes scheduling margin after its three bounded close writes, so a handler completing at the final write deadline is not mistaken
  for a leaked socket under sanitizer or production shutdown load. Server transport probes are now idle-only: decoded non-Pong traffic is published before awaited application
  processing, skips an unnecessary probe, or cancels an outstanding one. Exact matching Pongs still record RTT, stale Pongs still cannot satisfy a probe, and genuine silence still
  closes `4003`.

### Changed

- Rate-limit protocol-v3 unsupported-format advisory errors per sender and recipient while preserving an exact `DeliveryReport` for every omitted sequence. Mixed-encoding malformed
  payloads can no longer double each relay into an unbounded report/error stream; later advisories include the number suppressed since the prior notice.

## [0.4.0] - 2026-07-12

### Added

- Add server-initiated RFC 6455 liveness probes (P10.E4). By default each connection receives a transport-level Ping every 10 seconds and must return the matching Pong within 5
  seconds or close with `4003 activity_timeout`. The probes bypass application delivery queues, require no client protocol change, bound Ping socket writes independently of the
  Pong deadline and map failures to `4003 activity_timeout`, use unpredictable nonzero probe nonces, reject Pongs observed before the socket write begins, accept matching Pongs
  through the exact deadline, preserve the first matching reply against later unsolicited Pongs, record probe receipt before asynchronous activity refresh, and publish timeout and
  round-trip latency metrics measured at Pong receipt. Operators can set `websocket.server_ping_interval_secs` to `0` to disable them. Timeout logs are emitted only when activity
  timeout wins the connection close race; the ping-timeout counter increments only for a missed Pong deadline that wins that race, never for observation-channel shutdown.
  Documentation names the exported Prometheus series and consistently distinguishes these WebSocket probes from application pings, and reflects the 24-connection default in
  examples and deployment guidance.
- Added protocol-v3 delivery classes and exact gap accountability (P10.E2). JSON `GameData` now supports `reliable` (the default), keyed `latest`, and `volatile`; raw binary game
  data remains reliable. Per-connection data and generation-scoped priority control queues enforce class-specific conservation, while `DeliveryReport` publishes cumulative
  per-class outcomes plus up to 256 exact `(sender, epoch, sequence range, reason)` omissions per frame before later data can expose a gap. Additional ranges roll into further
  reports. Recipient room/spectator transitions remain ordering barriers. Reliable capacity timeout, maximum outbound/write sojourn, and inability to preserve exact accountability
  all fail closed with `4002 slow_consumer`. The frozen v2 wire shape and reliable FIFO behavior are unchanged. Operators gain raw JSON `connections.delivery_by_class` snapshots
  and Prometheus `signal_fish_websocket_delivery_class_outcomes_total{class,outcome}` totals. Every v3 binary delivery now carries the same mandatory MessagePack `from_player` /
  `encoding` / opaque `payload` / `seq` / `epoch` envelope, including JSON and reserved rkyv payload paths; frozen v2 bytes are unchanged.
- Added graceful shutdown drain (P10.E3). `SIGTERM`/Ctrl-C now stop new WebSocket upgrades, reject room-creating joins with `SERVER_DRAINING`, send v3 clients a best-effort
  `GoingAway { deadline_ms, retry_after_secs }` advisory, then close remaining sockets with `4000 server_shutdown` after `server.drain_grace_secs` (default 30; `0` closes
  immediately). Shutdown-drain closes do not arm reconnection tokens because the single instance is exiting; clients should create or join a fresh room on another healthy instance.
- Added v3-only `Reconnected.sender_watermarks` (P10.E5). A v3 reconnect now carries every current room member's authoritative `(epoch, seq)` relay tail, allowing clients to
  re-baseline after missed `GameData` that is deliberately not replayed. The field is omitted for negotiated-v2 reconnects, preserving the frozen v2 wire shape.
- Added the v3-only `ProtocolInfo.transports` capability array (P10.E8). A negotiated-v3 handshake now advertises the current server message lane as `["websocket"]`, reserving the
  protocol seam for a future relay transport without another negotiation redesign. Negotiated-v2 `ProtocolInfo` frames still omit the field, so the frozen v2 JSON and MessagePack
  wire snapshots stay byte-identical. The contract is documented in `docs/protocol.md`, `docs/concepts/protocol-versions.md`, the Rust client guide, the AsyncAPI schema, and the v3
  canonical samples.
- Added the protocol-v3 incarnation `epoch` (P10.E1) beside the relay `seq`. Every relayed `GameData` / `GameDataBinary` to a v3 recipient now carries an `epoch: u32` — a monotonic
  per-sender counter (tracked per connection, not reset on a room switch) that increments once per incarnation of the sender's membership (its first-ever incarnation is 1; each
  join-after-leave or reconnect increments it) while `seq` restarts at 1 within each epoch. The pair `(epoch, seq)` is lexicographically increasing in data-lane order, making a
  `seq` reset **self-describing** (GAP-8). Priority peer-lifecycle control may overtake an already-queued old-epoch tail; clients account for that tail but suppress it from
  application state after the lifecycle change. Each member's current epoch is also carried on the room snapshots (`RoomJoined.current_players[].epoch`,
  `SpectatorJoined.current_players[].epoch`, `PlayerJoined.player.epoch`, `PlayerReconnected.epoch`, and the `Reconnected` member snapshot) so a v3 recipient can baseline a sender
  before its first relayed frame. The epoch is captured into the reconnection record at disconnect and resumed at `last_epoch + 1` on reconnect, so it stays strictly increasing
  across a sender's absence for a recipient that never left. Like `seq`, `epoch` is stripped for pre-v3 recipients — the v2 wire stays byte-identical (golden snapshots unchanged).
  Covered by `tests/v3_reliability_wire_golden.rs`, `tests/v3_game_data_sequencing_e2e.rs`, and the `src/websocket/sending.rs` unit tests; documented in `docs/protocol.md` and
  `spec/signal-fish-protocol.asyncapi.yaml`.
- Added the flagship `EndToEndGapAccountability` TLA+ model (`formal/tla/EndToEndGapAccountability.tla` + `_Small.cfg` + `_Sim.cfg`) — P10.D4. It composes three previously separate
  contracts (`SequencedRelay` per-`(sender, room)` stamping, `ReconnectReplay`'s bounded replay ring + eviction watermark, and `ConnectionTeardown`'s slow-consumer eviction) into
  one behavior and proves the client-facing promise: driven only by what the server puts on its socket, a client can classify every sequence discontinuity (`ClientCanClassify`), no
  evicted frame ever resurfaces out of order (`DroppedNeverObserved`), and the reconnection snapshot heals the tail dropped at eviction (`MembershipEventuallyHonest`). It is the
  executable proof that the protocol-v3 P10.E5 per-sender `(epoch, seq)` watermarks (`Reconnected.sender_watermarks`) are necessary — a reconnecting client cannot otherwise tell
  its own outage gap from relay loss. Three seeded bugs prove non-vacuity (`SingleFlagBug` and `NoBaselineResetBug` violate `ClientCanClassify`; `NoSnapshotReconcileBug` violates
  `MembershipEventuallyHonest`), all pinned `FALSE` in the checked configs.
- Added a bounded-simulation runner mode to `scripts/run-tla-model-check.sh`: a configuration whose basename ends `_Sim` is checked by `tlc -simulate` (`num=20000 -depth 80`)
  instead of exhaustive enumeration, for a state space deliberately too large to enumerate. It shares the module's invariants and still fails the run on a violation (TLC exits
  non-zero under `-simulate`); everything else stays exhaustive and CI-gating.
- Added the `DeliveryClasses` TLA+ model (`formal/tla/DeliveryClasses.tla` + `_Small.cfg`) — spec-first for the protocol-v3 P10.E2 delivery classes (reliable / latest / volatile).
  It pins the per-class accounting contract: `ReliableConservation` (reliable never coalesced), `LatestConservation` / `VolatileConservation` (each class only in its legitimate
  buckets), `AccountedSupersession` (every coalesced-away id is ledgered — held always, since the ledger write is atomic with the supersession), `LatestValueLastWrite` (≤1 queued
  latest per key; the queued rep is newest), and `ReportHonest` (the out-of-band `DeliveryReport` never overstates). Four seeded bugs prove non-vacuity — `SilentSupersedeBug`,
  `CoalesceReliableBug`, `MisdropLatestBug`, `ReportOverstateBug` (each violating its intended invariant) — all pinned `FALSE` in the checked config (green in the auto-globbed
  suite). `latest` never backpressures (a new-key send on a full queue drops the oldest volatile value or the latest arrival). The later `ScalarInPlaceBug` seed formally disproved
  the proposed per-successor `supersedes_from` scalar: interleaved A1, B2, A3 would falsely report live B2 and could write A3 before B2. The implementation instead appends the
  successor, preserves global queue order, and publishes an exact `DeliveryReport` gap on the priority control lane.
- Added the `ControlPriorityDelivery` TLA+ model (`formal/tla/ControlPriorityDelivery.tla` + `_Small.cfg`) — spec-first for the protocol-v3 P10.E2 delivery revision (merged before
  the code). It pins the two properties the queue split must satisfy, composing with the #131 `DeliveryContract` substrate: `ControlAgeBounded` (within an active recipient
  generation, control rides a separate queue drained strictly before data -- never starved behind a data backlog) and the `DeliveryEventuallyResolves` liveness (a frame that sits
  too long triggers a sojourn close, so `enqueued ~> written ∨ closed` holds even against a peer that pings but never reads — resting only on `WF(Tick, SojournEvict, CloseFinish)`,
  never on writer fairness). Two seeded bugs prove non-vacuity: `SingleQueueBug` (control misrouted onto the data FIFO) violates `ControlAgeBounded`, and `NoSojournEvictionBug`
  violates the liveness. Both are pinned `FALSE` in the checked config (green in the auto-globbed suite); `PerClassConservation`, `CtrlDropsAreLoud`, and `StalenessBounded` are
  also checked.
- Added the `SenderPacingReaper` TLA+ model (`formal/tla/SenderPacingReaper.tla` + `_Small.cfg` / `_Boundary.cfg`) — the repo's first discrete-time (`now` + `Tick`) spec —
  formalizing BUG-2, the timeout inversion the config cross-field check prevents: a healthy sender parked on the broadcast `join_all` while a slow recipient drains must never be
  evicted by the activity reaper (`HealthySenderNeverReaped`). A `TimeoutInversionBug` seeded constant (effective grace = `ping_timeout`, the `slow = ping` boundary) reproduces the
  healthy-sender eviction for non-vacuity; the checked configs pin it `FALSE` and are green in the auto-globbed `scripts/run-tla-model-check.sh` suite. By modeling the pre-park
  delay (the `maybe_update_last_seen` DB write + `rooms` lock between the activity record and the park), the model derives that `slow_consumer_timeout_ms >= ping_timeout * 1000` is
  unsafe (same units — ms; `ping_timeout` is seconds) — exactly the region `validate_config_security` rejects — so the strict `<` is the necessary floor (documented in
  `formal/README.md` and the check's comment, with the not-proven-sufficient margin caveat). No behavior change to the A2 check.
- Added the `RoomLifecycleGC` TLA+ model (`formal/tla/RoomLifecycleGC.tla` + `_Small.cfg` / `_WindowBoundary.cfg`) formalizing the room garbage-collection contract behind the BUG-1
  fix: a room whose members are active is never reaped (`ActiveRoomNeverReaped`) and a room holding an unexpired reconnection record is never reaped (`ReconnectWindowRespected`). A
  `StaleActivityBug` seeded constant reproduces the pre-fix behavior (both invariants violated) for non-vacuity; the checked configs pin it `FALSE` and are green in the
  auto-globbed `scripts/run-tla-model-check.sh` suite.
- Added split-brain seeded-bug constants to two v3 TLA+ models, making the single-instance boundary of the relay/reconnect contracts (ARCH-10) executable: `SplitBrainStampBug` in
  `formal/tla/SequencedRelay.tla` (a second instance stamps the same sender's stream from an independent counter → `GapAccountable` violated) and `SplitBrainCounterBug` in
  `formal/tla/ReconnectReplay.tla` (a reconnect served by a second instance that join-created the room fresh → `ReplayFaithful` / `StatusHonest` violated). Both are pinned `FALSE`
  in the checked configs (state spaces unchanged, still green in the auto-globbed suite); each spec header carries its minimal counterexample trace. A new "Single-instance theorems
  (split brain / ARCH-10)" section in `formal/README.md` catalogs which invariants are single-instance theorems and states the LB room-affinity requirement.
- Added protocol v3 (strictly additive; clamp `protocol.max_protocol_version` back to `2` — pure v2 — to disable, since v3 is now the current version): relayed `GameData` /
  `GameDataBinary` delivered to a v3 recipient carry a server-stamped per-`(sender, room)` `seq` starting at `1` and strictly increasing per sender. Exact prior `DeliveryReport`
  ranges account for intentional same-epoch gaps; pre-v3 recipients receive byte-identical frames with no `seq` key. Documented in `docs/protocol.md` ("Protocol v3 delivery
  reliability") and the AsyncAPI spec; pinned by `tests/v3_reliability_wire_golden.rs` and `tests/v3_game_data_sequencing_e2e.rs`.
- Added the v3-only `RelayStats` server message (config-gated by `websocket.delivery_stats_interval_secs`, default `0` = disabled, must be ≤ 3600): periodic per-connection
  cumulative delivery accounting (`sent_to_you`, `dropped_for_you`, `backpressure_events`) for aggregate diagnostics. These counters do not identify or authorize an exact sequence
  gap; `DeliveryReport` owns that contract.
- Added semantic WebSocket close codes (RFC 6455 private range, stable assignments): `4001 auth_timeout`, `4002 slow_consumer`, `4003 activity_timeout`, `4004 idle_timeout` (`4000
  server_shutdown` reserved; plain unregistration closes with a normal `1000`). The code rides the close frame itself, so a client that never receives the best-effort farewell
  `Error` can still attribute the disconnect. Documented in `docs/protocol.md` ("Close codes"); pinned by `tests/close_code_semantics_e2e.rs`.
- Added `RoomJoined.reconnection_token` and `Reconnected.reconnection_token` (v3+ recipients only; absent on the v2 wire): the reconnection token is now minted at room join and
  rotated on every join/successful reconnect, making reconnection usable by real clients (previously the token was minted only after the socket closed and never reached any wire
  path). The token's claim window is still armed at disconnect (`server.reconnection_window` from the disconnect), so pre-issuing does not widen it.
- Added an honest `Reconnected.replay` status (`complete` | `truncated` | `unavailable`, v3+ only) and made event replay real: room-uniform control events broadcast while a
  reconnection is pending are now captured (previously `missed_events` was always empty) and a ring-eviction watermark reports truncation honestly. `GameData` and the per-recipient
  `GameStarting` are deliberately never replayed. New `signal_fish_reconnection_events_evicted_total` counter.
- Added transport-layer WebSocket frame/message caps derived as `2 × security.max_message_size`: grossly oversized frames now terminate the connection before the server buffers
  them (previously the library defaults allowed ~16 MiB of buffering per frame before the application-level check ran); messages just over the limit keep the polite
  `MessageTooLarge` error frame. Config validation now rejects `security.max_message_size = 0` with a direct diagnostic.
- Added delivery-conservation counters (`signal_fish_websocket_delivery_attempts_total`, `..._deliveries_enqueued_total`, `..._deliveries_channel_closed_total`,
  `..._deliveries_canceled_total`) carrying the invariant `enqueued + channel_closed + canceled ≤ attempts ≤ enqueued + channel_closed + canceled + dropped`, asserted by every
  relay-touching e2e test.
- Added an extensive delivery verification stack: real-socket wedged-write/backpressure tests, a delivery ledger (zero-loss-or-loud-disconnect as a machine-checked predicate), a
  chaos TCP proxy (pause/throttle/fragment/RST), rate-controlled soaks, a reconnect-churn leak check, a concurrency schedule-explorer, real-world scenario suites, a multi-process
  suite (SIGSTOP / SIGKILL against real client and server processes), a starved-runtime conformance matrix in the native reference client (`--runtime`, `--tick-stall-ms`), four
  TLA+ models with seeded-bug non-vacuity counterexamples, five new Z3 proof sets, two stateful fuzz targets, and model-based proptests — plus a `verification-nightly.yml` CI lane.
- Added the mandatory `Ping` keepalive (with a `Pong` deadline) to both reference clients, a `bufferedAmount` guard and a distinct `SLOW_CONSUMER` arm to the browser reference
  client.
- Added two WebSocket delivery config fields: `websocket.send_queue_capacity` (default `1024` messages; must be ≥ 1) bounds the per-connection outbound message queue — previously
  hard-derived as `batch_size * 4` (40) — and `websocket.slow_consumer_timeout_ms` (default `5000`; must be > 0 and ≤ 600000) bounds how long delivery may wait on a full queue
  before the recipient is disconnected as a slow consumer. Both are documented in `docs/configuration.md` and pinned by the config-reference drift guards in
  `tests/config_and_endpoints_tests.rs`.
- Added the `SLOW_CONSUMER` error code (connection lifecycle): sent best-effort as a final `Error` frame before the server closes a connection whose outbound queue stayed full past
  `websocket.slow_consumer_timeout_ms`, so clients can distinguish "you could not keep up" from other disconnects.
- Added the `ACTIVITY_TIMEOUT` error code (connection lifecycle): sent best-effort by the activity reaper before it evicts a connection that produced no messages within
  `server.ping_timeout`, keeping it distinct from the socket-level `CONNECTION_IDLE_TIMEOUT` close.
- Added two Prometheus counters for delivery health: `signal_fish_websocket_backpressure_events_total` (times a full outbound queue forced delivery to wait for capacity; the
  message was still delivered) and `signal_fish_websocket_slow_consumer_disconnects_total` (connections force-closed because their outbound queue stayed full past the timeout). The
  existing `signal_fish_websocket_messages_dropped_total` help text now clarifies it counts server messages abandoned together with a closed or closing connection.
- Cross-platform prebuilt release binaries: `release.yml` now builds a standalone `signal-fish-server` executable for Linux (x86_64, aarch64), macOS (x86_64, Apple Silicon), and
  Windows (x86_64, aarch64) and attaches each as a SHA-256-checksummed archive to the GitHub Release, so Windows / macOS / ARM users no longer need a Rust toolchain or Docker. The
  supported target list is pinned by `REQUIRED_RELEASE_TARGETS` in `tests/ci_config_tests.rs`.
- Multi-architecture drift guards in `tests/ci_config_tests.rs` (`test_docker_publish_builds_multi_arch_manifest`, `test_dockerfile_cross_compiles_for_target_platform`,
  `test_release_workflow_builds_all_platform_binaries`, `test_release_workflow_attaches_binaries_with_checksums`) so the container manifest and release-binary matrix can never
  silently regress to a single platform again.

### Fixed

- Fixed a room-lifecycle GC bug where every room was deleted a fixed interval after **creation** regardless of activity (default `inactive_room_timeout` = 1 h) —
  `Room.last_activity` was written only at creation and never refreshed (both refresher methods had zero call sites), so a session over an hour old was reaped with players still in
  it, and a long-lived room that emptied was deleted immediately, collapsing the reconnection window (reconnects failed `RoomNotFound` with still-valid tokens). `last_activity` is
  now refreshed on join, on a real leave/disconnect, and once per inbound message on the throttled liveness path — covering pings, relayed `GameData` (JSON and binary), and WebRTC
  `Signal` traffic uniformly; the empty-room clock keys off `last_activity` (not `created_at`) so both cleanup paths agree; and room GC never deletes a room that still holds an
  unexpired reconnection record (`ReconnectionManager::rooms_with_active_reconnections`). Startup validation additionally rejects `server.heartbeat_throttle_secs >=
  server.inactive_room_timeout`, so the throttled refresh can never lag the reaper and re-open the bug by misconfiguration.
- Fixed a config timeout-inversion where a legal combination evicted a **healthy** sender: with `websocket.slow_consumer_timeout_ms ≥ server.ping_timeout · 1000`, a sender parked
  on the broadcast fan-out for a slow recipient could outlast the activity-reaper deadline and be closed `4003` before its slow recipient was ever disconnected. Startup validation
  now rejects that combination (cross-field check, guarded on `ping_timeout > 0`).
- Fixed `game_data_messages` (`signal_fish_game_data_messages_total`) reading a permanent `0`: the metric was exported to Prometheus but never incremented. It is now counted once
  per relayed `GameData` message at the relay funnel.
- Fixed an orphaned reconnection replay buffer (found by the new `fuzz_reconnect_tokens` fuzz target): a player re-registering a disconnect from a NEW room replaced its pending
  record and left the old room's replay ring alive forever — capturing control events and replaying ghosts for a room with nobody pending.
- Fixed a send-task race (found by the close-code e2e suite) where a connection's write loop ending in the same instant a close reason was requested could lose the reason — and
  with it the semantic close code — because the unbiased `select!` took the loop-ended arm; terminal paths now re-check the close listener non-blockingly.
- Fixed [#131](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/131): the relay silently dropped `GameData` under burst — each connection's outbound queue was a
  small bounded channel (`batch_size * 4` = 40 messages) written with a fire-and-forget `try_send`, so a burst that outpaced one recipient's drain rate discarded messages with only
  a metric to show for it. The server no longer silently drops reliable delivery: the fast path is a non-waiting try-enqueue, but a full reliable queue makes delivery wait (true
  backpressure) for up to `websocket.slow_consumer_timeout_ms`, and only a recipient that stays full past that timeout is disconnected as a slow consumer (metrics + warning log +
  best-effort `SLOW_CONSUMER` error frame, then the close). Room senders are paced to their slowest healthy recipient; a dead recipient costs reliable senders at most one timeout
  window before it is evicted. Protocol-v3 `latest` / `volatile` omissions are instead explicit in `DeliveryReport`. Covered end to end by `tests/relay_backpressure_e2e.rs`;
  delivery semantics are documented in `docs/protocol.md`.
- Undeliverable binary game data is no longer silently dropped by the send path: a payload that cannot be converted for a recipient (e.g. an internal binary encoding relayed to a
  JSON-only client) now surfaces an explicit `Error` frame with code `UNSUPPORTED_GAME_DATA_FORMAT` to that recipient in place of each undeliverable payload. A v3 recipient first
  receives an exact `DeliveryReport` gap; the aggregate drop metric still increments.
- Hardened release and documentation validation: `release.yml` now skips binary attachment with a clear diagnostic when no `release-binary-*` artifacts exist, uses an existing
  `actions/download-artifact` tag, and the workflow hygiene job can verify pinned GitHub Action tags exist upstream. Documentation version scans now prune vendored `third_party/`
  Markdown while rejecting unsyncable versionless `signal-fish-server` dependency examples.
- Fixed [#122](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/122): the published `ghcr.io/ambiguous-interactive/signal-fish-server` image was built only for
  `linux/amd64`, so pulling it on ARM64 Linux (AWS Graviton, Ampere, Raspberry Pi, Apple Silicon under Docker) failed with `no matching manifest for linux/arm64/v8`.
  `docker-publish.yml` now builds a single multi-architecture manifest covering `linux/amd64`, `linux/arm64`, and `linux/arm/v7`. The Rust binary is cross-compiled natively on the
  build runner (the heavy compile never runs under emulation; only the trivial runtime-image setup does), and the `Dockerfile` resolves the cross toolchain per target arch
  (build-host-agnostic via `$BUILDARCH`).

### Changed

- **Consolidated the pre-release protocol into a single v3.** The delivery-reliability features that were briefly developed behind a separate `protocol_version: 4` (server-stamped
  `GameData.seq` + incarnation `epoch`, and the opt-in `RelayStats` frame) now negotiate under **v3** — there is no v4. v3 is the single unshipped/mutable "current" version (WebRTC
  signaling AND delivery reliability), additive over the frozen v2 floor. `SERVER_MAX_PROTOCOL_VERSION` and the `protocol.max_protocol_version` default are now **3**; a client that
  still advertises `4`/`5` is clamped to 3. v2 remains byte-frozen (the pre-v3 forms are unchanged). Net effect for consumers: a client obtains the reliability surface by
  negotiating v3 rather than v4. The `[Unreleased]` entries that referenced "v4" describe these same features as they now ship — under v3.
- The activity reaper (`ConnectionManager::collect_expired_clients`) and the heartbeat-update throttle (`ConnectionManager::should_update_last_seen`) now read the Tokio runtime
  clock (`tokio::time::Instant`) instead of `std::time::Instant`. Production behavior is unchanged — outside a paused runtime `tokio::time::Instant` wraps the same monotonic std
  clock — but tests can now drive these windows deterministically with `tokio::time::advance()` under `#[tokio::test(start_paused = true)]` at zero wall-clock cost. The
  `heartbeat.rs` reaper test that previously relied on a real 25 ms sleep is now paused-clock and instant.
- Raised `security.max_connections_per_ip` default `10` → `24`. Ten silently refused the 11th concurrent connection from one IP, so a 16-player session behind a single NAT (LAN
  party, office, venue) could not connect. `24` covers 16 players plus spectators and reconnect churn. (The per-room player count is bounded separately by that room's
  `max_players`, default `8`.)
- SDK platform/version enforcement (`protocol.sdk_compatibility.enforce`) now defaults to `false` (opt-in): with the old default the prepopulated platform list made a
  default-config server reject every client that did not claim to be a known engine — including `platform: None` and custom/Rust clients. Deployments shipping engine SDKs re-enable
  it explicitly.
- `protocol.max_protocol_version` now defaults to `4`.
- The `PlayerReconnected` notification fan-out is concurrent (bounded by the slowest recipient) instead of serial per recipient.

## [0.3.0] - 2026-06-20

### Added

- Added `tests/docs_site_consistency.rs`, a documentation-accuracy regression guard that ties the published docs to source: it asserts `docs/reference/error-codes.md` documents
  every `ErrorCode` variant, `docs/protocol.md` documents every `ClientMessage` / `ServerMessage` variant and the user-facing wire enum tokens (all parsed from `src/protocol/`),
  the public docs carry no stale/removed protocol tokens (including the `relay_type: "WebRTC"` value drift), and every intra-`docs/` `#anchor` link resolves identically on both
  GitHub and the MkDocs Pages site — the two renderers slugify headings containing `/` differently, so an anchor hand-written for one silently 404s on the other.
- Added a [Platform Integration Guide](docs/guides/platform-integration.md): per-platform WebRTC-stack guidance for browser, native desktop, mobile, Steam, Godot, Unity, and
  Unreal, plus the universal v3 client contract (relay floor, opaque matchbox-shaped signal payloads, the two-channel data layout, stateless glare resolution) and the cross-stack
  interop traps (Chrome/Safari `.local` mDNS candidates, SCTP `a=sctp-port` vs legacy `sctpmap`, DTLS/BUNDLE, the no-raw-UDP-in-browsers constraint). Wired into the MkDocs nav, the
  docs landing page, and the Handoff & Topologies "See also". The browser and native rows are demonstrated end to end by the in-repo reference clients; the mobile, Steam, and
  engine rows are integration notes for out-of-repo builds.
- Added ICE pre-gather on `RoomJoined` / `Reconnected` (the deferred "RoomJoined ICE pre-gather" refinement): both payloads gain an optional `ice_servers` field carrying the same
  composed ICE list a WebRTC `SessionPlan` delivers — the operator's static `session.ice_servers` first, then the `[turn]` block's STUN entry, then a freshly minted per-player TURN
  credential (built by the single shared composition seam `composed_ice_servers_for`, so the two surfaces can never drift) — letting v3 WebRTC-capable clients start gathering ICE
  candidates during the lobby wait instead of adding that latency at game start. Strictly gated (the pure, exhaustively unit-tested `ice_pregather_eligible` predicate): the new
  `session.enable_ice_pregather` toggle (default `true`; the operator kill switch) AND `session.enable_webrtc` AND a non-relay desired topology for the game (a relay-desired game
  can never select a WebRTC plan, so minting for it would hand out credentials that can never be used) AND a non-`Finalized` room (a late join / reconnect into an active session
  receives its fresh ICE via the immediately following late-join `SessionPlan` — pre-gather is gated off there, so one logical join event never mints twice) AND a v3-negotiated
  recipient that advertised the `webrtc` transport AND the game's desired topology (the relay-desired argument applied per-recipient: the ladder seats a member on a rung only when
  it negotiated the rung's topology, so a relay-only-topology client can never appear in any WebRTC plan and its credential could never be used). In every other case the field is
  absent from the wire entirely (`skip_serializing_if`), so the v2 `RoomJoined` / `Reconnected` JSON and MessagePack bytes are untouched — all 44 v2 golden snapshots pass
  unchanged. The `SessionPlan` ICE list supersedes the pre-gather list (clients apply the most recent set; pre-gather credentials may expire during a long lobby). Observability:
  new `signal_fish_transport_ice_pregather_emitted_total` counter (one per payload that actually carried a non-empty list; an eligible joiner with no ICE configured emits no field
  and is not counted), and pre-gather-minted TURN credentials count on the existing `signal_fish_transport_turn_credentials_issued_total` total-issuance counter — for TURN capacity
  planning, issuance now scales with joins, not just finalizes (documented in `docs/deployment-turn.md`; `docs/protocol.md` and `docs/architecture/handoff-and-topologies.md`
  describe the wire field and gate). Covered end to end by the new `tests/v3_ice_pregather_e2e.rs` (composed list + per-player credential on join, raw-frame absence assertions for
  v2 / relay-only / kill-switch / WebRTC-disabled / relay-desired cases, STUN-only pre-gather with TURN disabled, late-join and reconnect single-mint invariants, and metrics
  deltas) plus a fully-populated `RoomJoined` line in the canonical v3 wire samples.
- Added the browser reference client as the in-repo standalone npm package `clients/browser/` (`signal-fish-reference-browser` — TypeScript, strict; NOT a crate, so every root
  cargo gate is untouched and `cargo package` still ships zero `clients/` files). The client drives a REAL Chromium `RTCPeerConnection` (the `chromium-headless-shell` build via
  `playwright-core` — actual browser ICE/DTLS/SCTP, not a Node WebRTC stack) through the full v3 flow as two esbuild bundles: an IIFE page engine (WebSocket wire + protocol state
  machine + RTCPeerConnection engine, a faithful port of the native client's orchestrator) and a Node ESM CLI that launches Chromium, bridges page events to stdout JSONL, and reaps
  Chromium on every exit path (bounded close-then-kill on all catchable exits plus a detached reaper covering SIGKILL — headless Chromium does not exit on its own when its parent
  dies). The JSONL stdout event contract, flag surface, and exit codes are identical to the native reference client's, plus a browser-specific `--mdns-obfuscation` flag that leaves
  Chromium's `.local` host-candidate obfuscation ON; the empirically pinned outcome is that P2P still establishes via the peer-reflexive path (the native webrtc-rs agent learns the
  browser's transport address from the browser's connectivity checks and tolerates the unresolvable `.local` candidate). The browser↔native interop matrix cells live in the native
  crate's harness behind the new `browser-interop` cargo feature (`clients/native/tests/browser_interop_e2e.rs`, locating the built CLI via the new `SIGNAL_FISH_BROWSER_CLI` env
  var; the default native suite is unchanged): mixed mesh N=3 with the full glare/channel matrix, a browser↔browser mesh, a host star with the browser as a non-host client, a
  crippled-ICE browser relay fallback, the mDNS `.local` trap cell, a pure-v2 browser flooring a mesh-preferring room, a mid-handshake server-close probe (exactly one `error` event
  carrying the real close reason, prompt exit 3), and a SIGTERM/SIGKILL teardown cell pinning that Chromium never outlives the CLI (graceful teardown and the detached,
  pid-reuse-guarded orphan reaper respectively) — all over loopback with zero external network access (the cached Chromium download at install time is the only fetch). Wired into
  CI via `scripts/run-browser-interop.sh` (which also gates `cargo fmt --check` plus `cargo clippy --features browser-interop` over the feature-gated cells) and the path-filtered
  `.github/workflows/browser-interop.yml` (npm + Playwright-browser caching, lockfile-pinned `playwright-core install` — never bare `npx`). Recorded the design decisions in
  ADR-0005 (`docs/adr/0005-browser-reference-client.md`) and documented the CLI, contract deviations, the mDNS posture, and the new matrix rows in `clients/browser/README.md` (the
  native README stays the canonical contract). Additive tooling/documentation only — no server runtime behavior or wire-format changes.
- Added the native Rust reference client as the in-repo standalone package `clients/native/` (`signal-fish-reference-native`, NOT a member of the root package — root
  lockfile/MSRV-build/coverage gates are untouched, `scripts/check-msrv-consistency.sh` pins the client's `rust-version` to the root MSRV, and the root `Cargo.toml` now carries
  `exclude = ["clients/"]` so `cargo package` ships no `clients/` files). The client drives a real WebRTC stack (webrtc-rs 0.17: actual ICE gathering, DTLS handshakes, SCTP data
  channels — one `reliable` + one `unreliable {ordered:false, max_retransmits:0}` channel per pair) through the full v3 flow, consuming the server crate's own protocol types via a
  path dependency (zero wire drift) and speaking the ADR-0002 matchbox `PeerSignal` payload shape with `IceCandidate` as the JSON-serialized `RTCIceCandidateInit`. stdout is a
  machine interface (one JSON event per line); flags drive room mode, ready barriers, channel exchange and relay-floor probes, deterministic ICE crippling, late-join gating,
  pure-v2 mode, and bounded run windows with documented exit codes. A multi-process interop harness (`clients/native/tests/interop_e2e.rs`) spawns the REAL server binary plus N≥3
  client processes over loopback (TURN disabled, zero STUN URLs — no external network) and proves the native↔native interop matrix cells: mesh N=3 full WebRTC with a live relay
  floor, host star N=3, crippled-ICE relay fallback, late-join full-plan seat-fill refreshes, and mixed v2/v3 relay-floor rooms. Wired into CI via `scripts/run-webrtc-interop.sh`
  and the path-filtered `.github/workflows/webrtc-interop.yml` (interop suite + a cargo-deny audit of the client's independent dependency graph against `clients/native/deny.toml`).
  Recorded the design decisions in ADR-0004 (`docs/adr/0004-native-reference-client.md`) and documented the CLI, the JSONL event contract, transport-status semantics, and the
  scenario matrix in `clients/native/README.md`. Additive tooling/documentation only — no server runtime behavior or wire-format changes.
- Added the TURN relay deployment surface (P8 "deployment docs"). `docker-compose.yml` now ships an optional `coturn` service behind the `turn` compose profile (`docker compose
  --profile turn up`), pre-wired for the coturn REST-credential scheme (`--use-auth-secret`) with the shared secret and realm interpolated from the environment; a plain `docker
  compose up` is unchanged. The service refuses to start when `TURN_STATIC_AUTH_SECRET` is unset or empty — an entrypoint guard exits with a clear message instead of silently
  minting credentials from an empty HMAC key (an open relay). The guard is a runtime check because compose interpolates `${VAR:?}` file-wide even when the profile is inactive,
  which would break a plain `docker compose up`. Added `docs/deployment-turn.md`, the TURN deployment guide: when TURN is needed (~15–20% of real-world P2P connections), the coturn
  quick start against the compose profile, a walkthrough of the ephemeral credential scheme (`username = "{expiry}:{player_id}"`, `credential = base64(HMAC-SHA1(secret,
  username))`) and its operational consequences, zero-downtime rotation of the shared secret (coturn accepts multiple secrets at once), managed TURN alternatives (Cloudflare /
  Twilio / Metered) and the out-of-band-credential workaround for the current `mode = "managed"` STUN-only stub, why signaling must run over `wss://` (DTLS fingerprints travel in
  the SDP, so plaintext `ws://` allows a machine-in-the-middle of the WebRTC encryption itself), and capacity planning. Added `docs/architecture/scaling.md`, the multi-node scaling
  notes: what state a node actually holds, the room as the scaling unit (room affinity is the only constraint a multi-instance deployment must preserve), the cross-node seams
  already present in the code, and the `region_id` / room-code-prefix plumbing. `docs/deployment.md` gains the TURN-profile section, room-affinity scaling guidance, and a
  `wss://`-specific security-checklist item, all cross-linked; both new pages join the mkdocs nav. Documentation and compose-profile changes only — no server runtime behavior or
  wire-format changes.
- Added `ServerMessage::PeerTransportStatus { peer_id, transport, connected }` (protocol v3 only), the peer fan-out of an accepted `TransportStatus` report: when a v3 client's
  report records a real per-connection state change (the first report, or a `(transport, connected)` transition — duplicates fan out nothing), every other member of its current
  room that negotiated v3 is told the new state (for example, the host's WebRTC path died and relay-path traffic should be expected). The reporter is excluded; a room-less
  reporter's state is still recorded but fans out nothing; delivery is per-recipient v3-gated (a v2 member never observes it) but deliberately not gated on the recipient's own
  transport capabilities, since this is informational status about a peer rather than an instruction to use that transport. Purely informational — the relay floor never closes.
  Added the `signal_fish_transport_status_fanout_total` Prometheus counter (one per fan-out event, not per recipient), the canonical wire sample, and protocol/architecture docs. v2
  wire bytes are unchanged (the message exists only on negotiated v3 connections).
- Added a formal-verification + property-testing layer for the protocol v3 session core. A TLA+ specification (`formal/tla/SignalFishSession.tla`) models the v3 session lifecycle —
  finalize-time plan selection, per-recipient `SessionPlan` emission, late-join / seat-fill pairing, and host-failover re-planning — mirroring `src/server/session_policy.rs` and
  `src/server/signaling.rs` action-for-action, and TLC exhaustively model-checks it across four configurations (`desired = mesh`, `desired = host`, `host` with WebRTC disabled, and
  a relay-floor model with both upgrade transports disabled) for the named invariants (back-compat v2 gating, plan legality, the host-validity self-heal contract, the
  desired-topology ceiling, sticky topology/transport, mesh glare antisymmetry, host-star shape, two-sided peer-capability filtering, the no-qualifier re-plan drop, and the
  relay-floor enabled-gate denial). A pinned, SHA256-verified TLC runner (`scripts/run-tla-model-check.sh`) and a path-filtered CI workflow
  (`.github/workflows/formal-verification.yml`) run the check on changes to the spec or the modeled source. Added proptest invariant suites over the real code: selection /
  host-election / peer-list properties (`src/server/session_policy_tests.rs`), v3 wire round-trips for JSON and MessagePack plus TURN-credential determinism
  (`tests/v3_wire_properties.rs`), and parser fuzz-hardening (`tests/protocol_fuzz_hardening.rs`) that asserts the decoders never panic on arbitrary bytes, mutated samples, or
  deep-nesting bombs — including a release-profile-only probe enforcing the measured MessagePack depth-limit stack margin on a default 2 MiB worker stack. Documented the layered
  approach in `docs/architecture/formal-verification.md` and the tool-choice rationale in ADR-0003 (`docs/adr/0003-formal-verification-and-fuzzing.md`). This is test/verification
  tooling only — no runtime behavior or wire format changes.
- Added ADR-0001 (`docs/adr/0001-protocol-v3-two-axis.md`) locking the protocol v3 design: additive capability-gated versioning, relay-as-floor invariant, opaque-signal routing,
  deterministic glare avoidance, and the `{Relay, Host, Mesh}` topology / `{Relay, Direct, WebRtc}` transport sets.
- Added ADR-0002 (`docs/adr/0002-matchbox-compatibility.md`) deciding that native signal payloads follow the matchbox `PeerSignal` shape (`Offer` / `Answer` / `IceCandidate`)
  inside the opaque `signal` field while the server stays matchbox-decoupled.
- Added golden v2 wire snapshot tests (`tests/v2_wire_golden.rs`) freezing the current v2 `ClientMessage` / `ServerMessage` JSON and MessagePack (`rmp_serde::to_vec_named`) wire
  format; any future diff is a breaking change and fails CI.
- Added protocol version and transport/topology capability negotiation (protocol v3 phase P1). `Authenticate` now accepts optional `protocol_version`, `supported_transports`
  (`relay` / `direct` / `webrtc`) and `supported_topologies` (`relay` / `host` / `mesh`) fields; the negotiated version + capabilities are persisted per connection. `ProtocolInfo`
  now advertises the negotiated `protocol_version` alongside the deployment's `min_protocol_version` / `max_protocol_version`. Added `protocol.min_protocol_version` (default 2) and
  `protocol.max_protocol_version` (default 3) config options with validation. Added a `/v3/ws` endpoint alias that shares the `/v2/ws` handler and defaults the protocol version to
  3 when the client omits it. The public router now mounts this alias only at the top level, avoiding a nested `/v2/v3/ws` route. This change is fully backward compatible: clients
  that omit the new fields on `/v2/ws` negotiate as pure v2 (relay-only) and observe byte-identical v2 behavior.
- Added per-room session plan / topology selection (protocol v3 phase P3). At lobby finalization (all players ready), the server now computes a single room-wide plan from the
  intersection of every member's negotiated capabilities and sends a per-recipient `ServerMessage::SessionPlan` (`{topology, transport, host?, peers, ice_servers?, fallback}`) to
  each v3-capable member after the unchanged `GameStarting`. The selection ladder is `mesh+webrtc` → `host+webrtc` → `host+direct` → `relay` floor, where any member lacking the
  required capability (or a disabled transport) downgrades the whole room to relay; host election prefers the authority, else the earliest joiner (smaller UUID tie-break); each
  recipient's `peers[].initiate` is set by the deterministic glare rule (mesh: lesser UUID offers; host: clients offer to the host, the host offers to none). A room that resolves
  to the relay floor sends every v3 member an explicit no-peer `relay`/`relay` plan; v2 members receive no plan and remain byte-identical. Initial pairing is delivered exclusively
  by `SessionPlan` at finalize. A join or reconnect into an already-`Finalized` room refreshes every current v3 member with a complete per-recipient plan while retaining the room's
  sticky topology and transport. `NewPeer` remains a decodable compatibility wire shape but is not emitted as the current membership-delta contract. This supersedes the P2 behavior
  where `NewPeer` fired on every lobby-fill join. Added a `[session]` config block (`default_topology`, `game_topology_mappings`, `enable_webrtc`, `enable_direct`, `ice_servers`)
  with validation; the new `IceServer`, `SessionPeer`, and `SessionPlanPayload` types are additive over the frozen v2 wire format (`host`/`ice_servers`/ credentials omitted when
  absent).
- Added ICE servers + ephemeral TURN credentials in the session plan (protocol v3 phase P4). A WebRTC `SessionPlan` now carries per-recipient `ice_servers`: the operator's static
  `session.ice_servers` (preserved verbatim) followed by the configured public STUN and, when `[turn].enabled` with `mode = "static_secret"`, a TURN entry whose `username` /
  `credential` are freshly minted **per recipient** via the coturn REST scheme — `username = "{expiry}:{player_id}"`, `credential = base64(HMAC-SHA1(static_auth_secret, username))`
  — so the static secret never reaches clients and each player receives distinct, time-limited credentials (all members of one finalize share a single `now + credential_ttl_secs`
  expiry). The HMAC is pinned to the RFC 2202 HMAC-SHA1 test vector. Non-WebRTC plans (`host+direct`, and the never-emitted relay floor) carry an empty `ice_servers` list, and a
  disabled `[turn]` block advertises only public STUN with no credentials. Added a `[turn]` config block (`enabled`,
  `mode` = `static_secret` | `managed`, `static_auth_secret`, `urls`, `stun_urls`,
  `credential_ttl_secs`, `managed_provider`, `managed_api_token`) with validation; `mode =
  "managed"` is a STUN-only stub in P4 (no outbound-HTTP dependency is added — provider minting
  is deferred). Added the `sha1` dependency. `Config.turn` is `#[serde(default)]`, so existing
  config files without a `[turn]` block still load and the v2 wire format is unchanged.
- Added the relay-fallback contract, transport status reporting, and transport metrics (protocol v3 phase P5). New optional, v3-only `ClientMessage::TransportStatus { transport,
  connected }` lets a client report its current data-path state (`{"type":"TransportStatus","data":{"transport":"webrtc","connected":true}}`); the server records it per connection
  and updates metrics, ignoring it from any non-v3 connection. A `connected:true` P2P transport (`direct`/`webrtc`) counts as a P2P establishment; `connected:false` counts as a
  relay fallback; `connected:true` with `relay` is "still on the floor" and moves no counter. The message is purely informational -- reported P2P state never disables `GameData`
  relay, although delivery failures can still close the physical socket loudly. Added Prometheus counters for the v3 transport surface:
  `signal_fish_transport_session_plans_emitted_total`, per-finalized-room topology (`signal_fish_transport_topology_{mesh,host,relay}_selected_total`) and transport
  (`signal_fish_transport_{webrtc,direct,relay}_selected_total`) selection, `signal_fish_transport_p2p_established_total`, `signal_fish_transport_relay_fallback_total`,
  `signal_fish_transport_signals_relayed_total`, and `signal_fish_transport_turn_credentials_issued_total`. Selection counters are recorded once per finalize in `emit_session_plan`
  (relay-resolved rooms included; the late-join path never counts, avoiding double-counting); `signals_relayed` counts a `Signal` after validation, before best-effort dispatch;
  `turn_credentials_issued` counts each minted TURN credential. Documented the client transport/fallback state machine, the unconditional relay guarantee, the two-data-channel
  recommendation, and the metrics in `docs/architecture/transport-fallback.md`. The v2 wire format is unchanged — adding a `ClientMessage` variant leaves every existing variant
  byte-identical.
- Added targeted WebRTC signal relay (protocol v3 phase P2). `ClientMessage::Signal { to, signal }` relays an opaque, server-uninterpreted payload (matchbox-compatible `Offer` /
  `Answer` / `IceCandidate`) to a single peer in the same room, dispatched on the best-effort relay path as `ServerMessage::Signal { from, signal }`. The additive
  `ServerMessage::NewPeer { peer_id, you_initiate }` compatibility shape was introduced with this phase; current finalized-room membership changes use complete `SessionPlan`
  refreshes instead. The deterministic glare rule (lesser UUID initiates) designates exactly one offerer per mesh pair; P3's host topology fixes this direction for star sessions
  (the client offers, the host answers). Same-room enforcement, WebRTC-transport negotiation, and a per-connection valid-signal rate limit (`rate_limit.max_signals`, default 600)
  are enforced. Rejected signal attempts use a separate `rate_limit.max_signal_errors` budget (default 60) so invalid targets and unsupported transports cannot bypass rate limiting
  or consume the valid ICE relay budget. These checks surface the new `CROSS_ROOM_SIGNAL`, `UNSUPPORTED_TRANSPORT`, `SIGNAL_TARGET_NOT_FOUND`, and `SIGNAL_RATE_LIMITED` error
  codes. All signaling is gated to v3 + WebRTC peers, so v2 clients never receive `Signal` or `NewPeer` and v2 wire behavior is byte-identical.
- Documented the protocol v3 wire contract and topology handoff (protocol v3 phase P6). Added a "Protocol v3 additions" section to `docs/protocol.md` (capability-negotiation
  handshake, the `Signal` / `NewPeer` / `SessionPlan` / `TransportStatus` messages, the `mesh+webrtc` → `host+webrtc` → `host+direct` → `relay` selection ladder, the late-join
  decision table, the glare/offerer rule, ICE/TURN credentials, and mesh + host sequence diagrams) and a new `docs/architecture/handoff-and-topologies.md` covering the finalization
  handoff seam and the three topologies. Added canonical v3 wire samples (`.llm/code-samples/protocol/v3-client-messages.jsonl`,
  `.llm/code-samples/protocol/v3-server-messages.jsonl`) referenced from `README.md`, `.llm/context.md`, and `.llm/context-protocol-and-scenarios.md`, plus a
  `tests/v3_protocol_samples.rs` test that deserializes every sample line into the real `ClientMessage` / `ServerMessage` types and asserts the `type` tag round-trips — the
  enforceable proof that the samples match the wire.
- Added mid-session re-planning for protocol v3 sessions (host failover + stored-plan consistency). Each non-relay finalize now records the room's _active session plan_ (topology,
  transport, host) — the single source of truth for the session the room is running — and removes it when the room empties or is cleaned up. Whenever a membership-touching event (a
  departure — explicit `LeaveRoom` or disconnect — or a late join/reconnect) finds a `host`-topology session whose stored host is no longer a member (or is seated but no longer
  capable of the session, after a reconnect that downgraded its negotiated capabilities), the server re-elects a host over the remaining members and re-issues a fresh per-recipient
  `SessionPlan` to every remaining v3 member — same sticky topology/transport, new `host`, freshly minted per-recipient TURN credentials for WebRTC — instead of leaving the room
  pointed at a dead host (the invalid-host trigger also self-heals wedge states such as a re-plan skipped by a transient storage error). Re-election is capability-aware: only
  members that negotiated v3 plus the sticky topology/transport pair are electable (the authority preference passes the same filter, so a seat-filling v2 or relay-only authority is
  never named host of a session it cannot run; otherwise authority preferred, else earliest joiner with a smaller-UUID tie-break), and when no member qualifies the stored plan is
  dropped — the session is over and the relay floor carries the room. A join/reconnect membership event still publishes an explicit relay plan to every current v3 member; a
  departure alone emits no replacement plan. Re-issued membership-refresh plan peer lists are capability-filtered on both sides by the same predicate: `peers[]` names only members
  that negotiated the session's sticky topology/transport, so a v3 member that did not (e.g. a relay-only seat-filler, or one with the WebRTC transport but not the session's
  topology) receives its (v3-gated) plan with an empty peer list and participates via the relay floor (`host` stays as elected, informational), and capable members never see it
  listed, so clients are never instructed to attempt pairs the plan itself excludes (or that `Signal` validation would reject); at finalize the filter is vacuous because plan
  selection requires every member to support the plan. After a late join or reconnect, every current v3 member receives its own complete tailored `SessionPlan` (current peers,
  glare-correct `initiate` flags, stored host, fresh ICE). The latest plan authoritatively replaces prior peer state; `NewPeer` is retained only as a compatibility wire shape.
  Topology/transport are sticky for the session lifetime (the selection ladder runs once at finalize and is never re-run mid-session). A membership event that heals an invalid host
  is served by the re-plan to every v3 member. No new message types and no wire-shape changes; all emission stays v3-gated. Added Prometheus counters
  `signal_fish_transport_session_replans_emitted_total` (one per host re-plan event — departure failover or late-join self-heal; not moved when no member qualifies and the plan is
  dropped) and `signal_fish_transport_session_plans_late_join_total` (one per joiner that received a late-join plan; a heal-served joiner counts on the re-plan event instead);
  `signal_fish_transport_session_plans_emitted_total` means one finalization publication for a room with v3 recipients, including the relay floor, and TURN credentials minted by
  re-plans/late-join plans count toward the existing `signal_fish_transport_turn_credentials_issued_total`.
- Added a protocol v3 multi-peer (N≥3) signaling conformance suite (`tests/v3_multipeer_e2e.rs`): full-lobby flows over real WebSockets pinning the global mesh glare matrix at
  N=3/N=4 (every unordered pair has exactly one offerer — the smaller UUID — and pairwise opaque signals relay byte-identically across all ordered pairs), the strict N=4 host star
  property (clients offer only to the host and never appear in each other's plans), the mixed v2+v3 relay floor (`GameStarting` for everyone, explicit relay plans for v3 only), N=4
  host-failover re-planning (one fresh star-correct plan per survivor naming the earliest-joined remaining member) plus an N=4 cascade variant (two consecutive host deaths, each
  wave re-electing and re-issuing from the surviving session state), seat-filling late join into a live mesh session (complete plan refreshes for the joiner and every v3
  incumbent), and the full wire reconnect flow (`Reconnected` / `PlayerReconnected` + complete plan refreshes, post-reconnect signals under the restored player id).
- Added a true multi-process conformance suite (`tests/v3_multiprocess_e2e.rs`) that spawns the compiled `signal-fish-server` binary as a real child process (per-test temp config
  via `SIGNAL_FISH_CONFIG_PATH`, free-port reservation with spawn retries, `/v2/health` readiness polling, and a kill-on-drop child guard so no orphan survives a panicking test): a
  3-peer mesh session over real TCP repeats the glare-matrix and pairwise-signal assertions across a genuine OS process boundary, and a SIGKILL + same-port restart proves clients
  observe the close, the in-memory reconnection registry dies with the process (old reconnect identities are rejected with `ReconnectionFailed`), and fresh sessions work against
  the new process. Enabled the tokio `process` feature for dev/test builds only.

### Security

- `--print-config` now redacts secrets (security hardening). The printed JSON replaces every **set** secret value with the marker `<redacted>` while leaving unset (`null` / empty)
  secrets as-is, so operators can still tell "configured" apart from "missing". Redacted fields: `security.metrics_auth_token`, `security.authorized_apps[*].app_secret`,
  `session.ice_servers[*].credential` (static TURN credentials), `turn.static_auth_secret`, and `turn.managed_api_token`. TLS file _paths_ are locations, not secrets, and stay
  visible. Backed by a future-proofing test that sweeps the serialized output of a fully-populated config for any string field whose key looks credential-like (`*secret*`,
  `*token*`, `*password*`, `*credential*`, `*api_key*`) and fails if one survives redaction (`Config::redacted_for_display`, `src/config/types.rs`).
- Added a dedicated cap on the serialized size of the opaque v3 `Signal` payload (P8 / Appendix I "cap signal payload size"). New config key `security.max_signal_bytes` (default
  `16384` — 16 KiB, generously above any real SDP/ICE payload and well under the 64 KiB `security.max_message_size` frame cap; must be `> 0` and ≤ `max_message_size`, larger values
  are rejected at validation as dead config). `handle_signal` measures the canonical serialized JSON length of the `signal` value before any relay work: payloads exactly at the cap
  relay unchanged, payloads over it are rejected with the new `SIGNAL_TOO_LARGE` error code without consuming the sender's valid-signal rate budget. The cap runs as step 0 of
  `handle_signal`, before the sender's v3+WebRTC transport gate, so a malformed, oversized `Signal` from ANY client is rejected with `SIGNAL_TOO_LARGE` — including a misbehaving v2
  client, which previously received `UNSUPPORTED_TRANSPORT` for it. Golden v2 wire behavior is unchanged for protocol-conforming v2 clients, which never send `Signal`.
- Added a post-authentication idle timeout on the WebSocket read path (P8 / Appendix I "idle-timeout"). New config key `websocket.idle_timeout_secs` (default `300`; `0` disables):
  an authenticated connection that produces no inbound frame of any kind (including Ping/Pong) for the configured window receives an `Error` with the new `CONNECTION_IDLE_TIMEOUT`
  code and is closed through the normal disconnect path, so the reconnection grace period still applies. The error is delivered on the connection's own outbound channel rather than
  through the message coordinator, because under production defaults the `server.ping_timeout` reaper (30s) has already unregistered a silent client from the coordinator long
  before the idle window (300s) elapses — a coordinator-routed error would be silently dropped. This closes a real gap: the existing `server.ping_timeout` reaper only removed
  server-side connection _state_ (and only counts `Ping` as activity) but never closed the socket, leaving zombie TCP connections holding file descriptors indefinitely. The 300s
  default cannot affect healthy clients, which already must heartbeat every ~30s to survive the state reaper. The pre-auth handshake remains bounded by the stricter
  `websocket.auth_timeout_secs`.
- Added a prominent once-at-startup warning when TURN is enabled but built-in TLS is disabled (`wss://` for signaling in production — DTLS fingerprints travel in SDP, so plaintext
  `ws://` signaling allows man-in-the-middle of the WebRTC peer connections). Emitted after logging initialization via `tracing::warn!`; deliberately a warning and never a hard
  error because reverse-proxy TLS termination (where `security.transport.tls.enabled` stays `false`) is the common production deployment
  (`config::should_warn_missing_signaling_tls`).
- Removed unmaintained `rustls-pemfile` dependency (RUSTSEC-2025-0134); PEM parsing now uses `rustls-pki-types` built-in `PemObject` trait.
- **Security review — three hardening fixes from an adversarial audit of the v3 signaling surface:**
- Bounded the v3 `TransportStatus` → `PeerTransportStatus` room fan-out. An accepted `TransportStatus` state change fans out 1→N to the reporter's room; it was the one
  client-triggered v3 control-plane emit path with no rate limit (the dedup gate is trivially defeated by alternating `connected`), unlike the targeted `Signal` relay. The
  accepted-change fan-out now consumes the same per-connection WebRTC control-plane budget as `Signal` (`rate_limit.max_signals`); over-budget changes are dropped silently (the
  message is informational and defines no error reply). The gate sits after the p2p/relay observability counters, the no-room early return, and recipient resolution, so accurate
  metrics are never suppressed and a room-less reporter, failed room-member lookup, or status report with no v3 room peers spends no budget; the per-connection transport state is
  always recorded regardless of the budget. (The dominant relay-floor `GameData` fan-out is intentionally bounded by other means — `max_message_size`, connection/room caps,
  best-effort sends — so this only closes the control-plane consistency gap with `Signal`.) Covered by `transport_status_fanout_is_bounded_by_signal_budget`.
- Reject zero-valued background-task interval configs at startup instead of silently killing the task at runtime (resource-exhaustion). `server.room_cleanup_interval`,
  `rate_limit.time_window`, and (when `websocket.enable_batching` is true) `websocket.batch_interval_ms` each become the period of a `tokio::time::interval`, which **panics** on a
  zero period — previously this killed the spawned task while the process kept serving, so a one-line operator typo silently disabled the maintenance sweep (unbounded
  room/client/token/lock growth), the rate-limiter cleanup (and the rate-limit windows themselves), or every connection's batch flush. `validate_config_security` now rejects these
  at startup with a field-named error. **Behavior change:** a config with one of these set to `0` that previously started (degrading silently) now fails fast at startup. As
  defense-in-depth for direct library construction (the server is part of the public API and may be built without running config validation), the three interval use sites also
  clamp to a non-zero floor, mirroring the existing dashboard-cache `.max(..)` zero-guard.
- Consolidated all secret comparison into a single constant-time helper and closed two non-constant-time compares. New crate-internal `security::constant_time_eq` (over `subtle`)
  is now the sole secret-comparison implementation, replacing two prior copies (`auth::middleware` and `security::token_binding`). The reconnection-token check
  (`reconnection::{validate,claim}_reconnection`) and the metrics bearer-token check (`websocket::metrics`) previously used short-circuiting `String`/`&str` `==`/`!=`, leaking via
  timing how many leading bytes matched; both now route through the constant-time helper, consistent with the app-secret path. (Exploitation was already impractical — the reconnect
  token is a 122-bit v4 UUID — so this is a consistency/defense-in-depth hardening, not a fixed vulnerability.)

### Fixed

- Fixed a class of CI failure where a root version bump silently invalidated the committed `clients/native` lockfile: it kept pinning the previous `signal-fish-server` version, so
  the `--locked` Browser Interop and WebRTC Interop builds failed with a cryptic "lock file needs to be updated" error after a multi-minute cold build. The lockfile is regenerated,
  and a new offline guard (`tests/workspace_lockfile_consistency.rs`) now fails fast in the always-on test suite if any git-tracked lockfile drifts from the root crate version —
  replacing that late, confusing failure with an instant, actionable one.
- Hardened the timing-sensitive end-to-end tests against CPU starvation on oversubscribed CI runners (the rare flake the `nextest`/`msrv`/`coverage` lanes hit then passed on
  re-run): the multi-process restart spawn now retries its fixed port with exponential backoff, the idle-timeout tests scale their window via `SIGNAL_FISH_TEST_TIMEOUT_MULTIPLIER`
  on the non-isolated `msrv`/`coverage` lanes, and redundant fixed startup sleeps were removed from the in-process server harnesses (also trimming suite wall-clock).
- Fixed the noisy `##[error]ENOENT` annotations that every full-test-suite CI job emitted (the `nextest`, `msrv`, and `coverage` jobs in `ci.yml`, plus `asan` in `ci-safety.yml`).
  Those jobs compile the `trybuild` UI test, which materializes a nested `<target>/tests` cargo workspace at test-run time; `Swatinem/rust-cache`'s restore-time cleanup then probes
  `<target>/tests/target` (a path trybuild never creates — it only writes `<target>/tests/trybuild`) in a non-awaited call, so the `opendir` rejection surfaces as an
  unhandled-promise `##[error]ENOENT` whenever a restored cache contains that directory. Each such job now drops `<target>/tests` before the post-run cache save, keeping the
  trigger out of the cache. This replaces the prior ineffective workaround (a `ci-safety` target-dir relocation and cache-epoch bump that never removed the trigger, so the noise
  persisted) and corrects the comment and test that falsely credited that epoch with preventing it. A new structural guard,
  `test_jobs_running_trybuild_under_rust_cache_drop_nested_target_dir`, parses every workflow and fails if any job that combines a `Swatinem/rust-cache` step with a full-suite test
  run omits the cleanup, so the whole class cannot silently regress as jobs are added.
- Fixed `JoinRoom` validation to report dedicated error codes for player-name and capacity failures: an invalid `player_name` now returns `INVALID_PLAYER_NAME` and an invalid
  `max_players` now returns `INVALID_MAX_PLAYERS`, instead of the generic `INVALID_INPUT`. Both codes were already defined and documented but never emitted, so a client switching
  on `error_code` could not distinguish a bad player name or capacity from any other malformed input (the sibling `game_name` / `room_code` validators already used their dedicated
  codes). Surfaced by a new red-green edge-case suite (`tests/v3_edge_cases_e2e.rs`).
- Fixed the Rust client guide's `GameDataEncoding` examples to match `ProtocolInfo.game_data_formats`: `rkyv` remains reserved/internal and is not advertised or negotiated by the
  server.
- Fixed widespread protocol-documentation drift found while reconciling the v2/v3 docs against source (a 52-finding audit). The embedded-server examples in `README.md` and
  `docs/library-usage.md` now call `EnhancedGameServer::new` with its real 11-argument signature (the v3 `session_config` / `turn_config` were missing) and read `ServerConfig`
  fields from the correct config sub-structs (`cfg.rate_limit` / `cfg.security` / `cfg.websocket`), so they compile. Corrected the `/metrics` response to its actual camelCase
  nested shape and documented metrics auth accurately (a single shared `security.metrics_auth_token` bearer token — and a hard startup error when `require_metrics_auth` is set
  without it — not an `app_id:app_secret` pair). Fixed the `supports_authority` default (it is `true`, so a freshly created room shows the creator as the authority) and the
  matching `is_authority` flags across the `RoomJoined` / `Reconnected` / `GameStarting` examples; corrected `relay_type` example values to the real default `"matchbox"` (v3
  transport is carried by `SessionPlan.transport`, not `relay_type`); the `GameData` example to the double-nested `{"type":"GameData","data":{"data":...}}` envelope; the clean
  room-code alphabet to 32 characters; the per-app rate limit as per-`app_id` (not per-IP); the failed-`Authenticate` handler to the `AuthenticationError` message and
  `INVALID_APP_ID` code; and the spectator, reconnection-token, and event-buffer descriptions to match server behavior. Added the Protocol v3 surface (transports/topologies,
  `SessionPlan`, targeted `Signal` relay, ICE pre-gather, self-hosted TURN credential minting, idle timeout) to the `docs/features.md` and `docs/architecture.md` overviews, and
  fixed cross-references that resolved on GitHub but 404'd on the MkDocs site by rewording the `TURN / STUN` and `ICE / TURN` headings so both renderers produce the same slug.
- Fixed CI reliability by normalizing all workflow `actions/checkout` pins to `v6.0.3`, making the browser interop Chromium teardown check tolerant of process-name/topology drift
  with better `/proc` diagnostics, and allowing doc-consistency version checks to read CRLF `.llm/context.md` lines correctly.
- Fixed the creator's stored `is_authority` flag so it matches `authority_player` in rooms created with `supports_authority: false`. `create_room` previously seeded the creator's
  `PlayerInfo` with `is_authority: true` unconditionally while correctly leaving `authority_player` unset, so the two wire surfaces derived from them could contradict each other:
  `RoomJoined.is_authority` (and the `Reconnected` payload) reported `false` while the v2 `current_players` list / `GameStarting`-adjacent peer metadata and v3 mesh
  `SessionPeer.is_authority` (copied from the stored flag) reported `true`. Both now derive from the same condition: in an authority-less room nobody — including the creator — is
  marked authority.
- Fixed a critical protocol v3 dead-session bug where the elected host disconnecting from a finalized `host`-topology room left every remaining client holding a `SessionPlan` that
  pointed at a dead host: authority was silently cleared, no host was re-elected, and no new plan was issued. Host departures now trigger the mid-session re-plan described under
  Added (re-election + fresh per-recipient `SessionPlan`s), hooked into `leave_room` so both explicit leaves and disconnects are covered.
- Fixed protocol v3 late-join/reconnect pairing recomputing the session plan over the current members instead of consulting the plan the room actually runs. A room that finalized
  to the relay floor (for example one v3 + one v2 member) could, after the v2 member departed and a v3+WebRTC player filled the seat, wrongly push clients of a relay session into
  WebRTC negotiation. Late join and reconnect now read the stored active session plan: an absent stored plan means the sticky relay floor, so every current v3 member receives an
  explicit no-peer relay plan while v2 members receive no plan; topology/transport are never re-selected mid-session.
- Fixed lobby finalization never persisting `lobby_state = "finalized"` to room storage (the in-memory coordinator only broadcast `GameStarting` and tracked ready state in its own
  map, so the stored room stayed `lobby`). A post-game departure therefore regressed the room to `waiting` and a refill replayed the whole lobby/ready/`GameStarting` cycle, and
  every `Finalized`-gated path (late-join/reconnect pairing, departure re-planning) was unreachable in production. The room coordinator now persists the finalized state (with
  player ready flags) under the room-operation lock before broadcasting `GameStarting`; a player joining a finalized non-full room now sees `lobby_state: "finalized"` (an existing
  v2 wire value) in `RoomJoined` instead of a spurious re-lobby cycle. Post-finalize `PlayerReady` toggles now receive `Error{error_code: INVALID_ROOM_STATE}` instead of mutating
  lobby state (matching the documented terminal `Finalized` state).
- Fixed protocol v3 `TransportStatus` validation so reports for transports that were not negotiated by the connection are ignored and no longer update per-connection status or
  inflate P2P / relay-fallback metrics.
- Fixed protocol v3 `TransportStatus` metrics so duplicate reports of the same `(transport, connected)` state no longer inflate P2P-established or relay-fallback counters; counters
  now move only on a first report or a real per-connection state transition.
- Fixed local CI summary accounting so PowerShell-backed checks all report a failure when `pwsh` is unavailable, required local policy scripts fail closed when missing, and
  aggregate check helpers continue to the final summary after recording failures under `set -e`.
- Fixed in-memory room-operation lock cleanup so lobby transitions, authority changes, distributed room operations, and `PlayerReady` finalization release distributed locks
  immediately instead of relying on TTL expiry; protocol v3 session-plan e2e tests now document their receive timeout as a CI scheduling budget, not lock TTL compensation.
- Corrected `heartbeat_throttle_secs` documentation to describe throttled `last_seen` heartbeat writes rather than heartbeat logs.
- Hardened Rust CI policy detectors by replacing hand-rolled comment/string/char stripping with `syn`-based source analysis. The `bash_command` import/call-site check now handles
  ASCII, escaped, byte, and delimiter char literals, lifetimes, raw strings, comments, aliases, and both import/call cfg mismatch directions; the direct `Command::new("bash")`
  guard now ignores text in strings and comments while retaining line diagnostics. The no-panics pattern scan now also delegates Rust syntax classification to a parser-backed
  integration test instead of shell brace scanning.
- Fixed the protocol v3 session-plan selection ladder so a `desired` topology acts as a _ceiling_ rather than an exact match: a `mesh`-preferring room that cannot run mesh now
  correctly falls back to `host+webrtc`, then `host+direct`, before the relay floor — instead of collapsing straight to relay (the previous code gated the host rungs on `desired ==
  host`). This matches ADR-0001 §1 and the documented `mesh+webrtc → host+webrtc → host+direct → relay` ladder. The ladder is now expressed as a single data-driven constant
  (`UPGRADE_LADDER`) walked by topology-richness rank, the four legal `(topology, transport)` pairings are enforced by `is_valid_pair` plus a `debug_assert!`, and an exhaustive
  selection-invariant test guards the whole class of topology/transport drift.
- Fixed finalized-room membership updates deriving incremental WebRTC pairing from topology alone. A join/reconnect now republishes one complete per-recipient `SessionPlan` to
  every current v3 member, so `host+direct` carries no ICE or WebRTC instructions, relay-floor rooms explicitly reset stale peer state, and WebRTC peer lists use the same
  capability predicate as `Signal` validation. `NewPeer` remains decodable for compatibility but is no longer the production membership delta.
- Hardened `session.ice_servers` validation to reject any blank or whitespace-only URL (even alongside valid ones) and to report an empty `urls` list distinctly, instead of
  accepting a server as long as a single URL was non-blank. Blank URLs are propagated verbatim to clients and break `RTCIceServer` parsing, so they are now a configuration error
  with an index-pointed message.
- Fixed README protocol-reference formatting for the `Reconnect` row and typical session-flow diagram alignment.
- Fixed config-token drift by documenting canonical lowercase/snake_case values, making related config enum deserialization tolerate legacy mixed-case tokens, and adding
  doc/reference guards.
- Fixed `CoordinationConfig::default()` so `membership_snapshot_interval_secs` uses the documented 30-second default instead of `0`.
- Fixed CI documentation failures by removing broken ADR links to an untracked local planning file and aligning ADR markdown with the repository lint rules.
- Fixed the production panic-policy violation in WebSocket capability deduplication by removing direct vector indexing and slicing.
- Hardened internal Markdown link validation so local checks fail when a link target exists locally but is not tracked by Git, matching clean CI checkout behavior.
- Fixed protocol v3 WebRTC reconnect behavior so restored peers are returned to room membership, every current v3 member receives a fresh authoritative `SessionPlan`, and the
  reconnector keeps its player identity for subsequent WebSocket frames and disconnect cleanup.
- Fixed reconnection claim handling so failed restore attempts release the claim, roll back partial room restoration, and let clients retry with the same token until the
  reconnection window expires.
- Fixed room-join coordination cleanup so max-room-cap denials and room-count storage errors release distributed locks immediately instead of waiting for lock TTL expiry.
- Fixed cross-platform hook/link-checker issues: shared PowerShell native-process helpers now avoid synchronous stream deadlocks, Bash hook scripts avoid Bash 4-only features, and
  the fast link checker initializes empty file sets safely.
- Fixed the Rustdoc Validation CI failure by repairing two broken intra-doc links introduced by the protocol v3 work: the `config` module overview now uses explicit
  `crate::config::*` paths (a bare `` [`session`] `` did not resolve), and `config::session` no longer links to the private `server::session_policy` module.
- Fixed the Advanced Safety (Miri) CI failure: the protocol v3 session-policy tests reached `chrono::Utc::now()` through a fixture helper, which aborts under Miri's REALTIME-clock
  isolation. The pure-logic tests now build fixtures from a deterministic `base_time()` constant, so they run under Miri and no longer depend on real-clock skew for host-election
  tie-breaks.

### Changed

- Upgraded the dependency tree to current releases. The only direct major bump is `tower-http` 0.6 → 0.7 (the CORS/trace middleware the server mounts); `bytes` moved 1.11 → 1.12
  and every other crate advanced to its latest semver-compatible version via a lockfile refresh. The root and reference-client lockfiles were regenerated together so the `--locked`
  CI, interop, and fuzz builds all resolve the same graph.
- **Lobby start is now explicit and `max_players` is a ceiling, not a required count.** In both protocol v2 and v3 the game no longer starts automatically when every player is
  ready, and a room no longer needs to be full to start. Players may `PlayerReady` / unready at any time while the room is open (any non-`Finalized` state), and the room is
  finalized only by a new explicit [`StartGame`](docs/protocol.md) client message. `StartGame` is accepted only when **every current player is ready** and the sender is authorized:
  the room's authority player if the room has one, otherwise **any** member. A single ready player may start (solo is allowed). On success the server broadcasts the unchanged
  `GameStarting` followed by a per-recipient `SessionPlan` for every v3 member (including an explicit relay-floor plan) — only the trigger changed. A departure no longer regresses
  a partially-full lobby back to `Waiting`; the remaining players keep their readiness and can still start. Rejected `StartGame`s return the new `GAME_START_NOT_READY` /
  `GAME_START_FORBIDDEN` error codes (an already-started room returns `INVALID_ROOM_STATE`).
- Tightened ICE URL validation in the `[session]` and `[turn]` config blocks (closing the scheme/deduplication check deferred from P4): every `session.ice_servers[].urls` entry
  must now start with one of the four ICE schemes (`stun:`, `stuns:`, `turn:`, `turns:`), every `turn.urls` entry with `turn:`/`turns:`, and every `turn.stun_urls` entry with
  `stun:`/`stuns:` — matched case-insensitively (URI schemes are case-insensitive per RFC 3986 §3.1) and requiring a non-empty remainder after the colon
  (`turn:host:3478?transport=udp` and IPv6 literals like `turn:[2001:db8::1]:3478` remain valid; a bare `stun:` or a space inside the scheme is rejected). **This is intentional
  fail-fast behavior:** a config that previously started with a malformed scheme (e.g. `http://example.com` or a typo like `trun:`) now fails validation at startup with the
  existing indexed message style (`session.ice_servers[i].urls[j] …` / `turn.urls[i] …`) instead of propagating a URL clients' `RTCIceServer` parsing would choke on. Like the
  existing blank-URL hygiene, the scheme check applies regardless of `turn.enabled`. The check lives in one shared private helper (`src/config/ice_url.rs`) used by both blocks.
  Exact-duplicate URLs (within one server's list or across a block's full URL set) additionally log a deterministic `tracing::warn!` but deliberately stay non-fatal, mirroring the
  existing warn-but-succeed precedent for the disabled-P2P topology warning.
- Simplified the Miri (Advanced Safety) job to run with `MIRIFLAGS=-Zmiri-disable-isolation`, which lets the interpreter service wall-clock (`clock_gettime`), entropy
  (`getrandom`), and `getcwd` syscalls instead of aborting on them. This structurally eliminates the entire "test reached an isolated syscall" failure class, so the bespoke guard
  for it — a discovery scanner (`scripts/check-miri-compat.sh`), its parser-contract regression (`tests/miri_compat_gate_tests.rs`), the blocking
  `test_wall_clock_tests_ignored_under_miri` check, the CI pre-flight step, and ~30 per-test `#[cfg_attr(miri, ignore)]` annotations — was removed. Ordinary time/UUID-using unit
  tests — including `tokio::spawn` concurrency tests on the default current-thread runtime, a useful target for Miri's data-race detection — now run under Miri (increasing
  undefined-behavior coverage); only `proptest!` cases stay annotated for this reason (hundreds of generated cases are too slow under the interpreter). Pre-existing
  `#[cfg_attr(miri, ignore)]` annotations on async tests that need real I/O, timers, or multi-thread runtimes are unrelated and untouched. A new
  `test_ci_safety_runs_miri_with_isolation_disabled` pins the flag against regression.
- Moved the optional feature compile matrix out of the default Rust test suite and into a single CI script step to avoid repeated nested Cargo builds in nextest, coverage, MSRV,
  Miri, and sanitizer jobs.
- Upgraded `sha2` from `0.10.9` to `0.11.0` and `hmac` from `0.12.1` to `0.13.0-rc.6` to align on `digest 0.11` and fix the `CoreProxy` trait bound build error.
- Bumped `hmac` from `0.13.0-rc.6` to `0.13.0` (stable release).
- Bumped `uuid` from `1.22.0` to `1.23.0`.
- Replaced `rustls-pemfile` with `rustls-pki-types` `PemObject` API for TLS certificate and private key loading, removing one dependency from the `tls` feature.
- Bumped `axum-test` dev-dependency from 18.7.0 to 19.1.1 (adapted test code for 19.x API changes).
- Bumped `tempfile` dev-dependency from 3.25.0 to 3.26.0.
- Bumped `tempfile` dev-dependency from 3.26.0 to 3.27.0.
- Bumped `tokio` from 1.49.0 to 1.50.0.
- Updated all transitive dependencies to latest compatible versions (`aws-lc-sys`, `cc`, `cmake`, `inventory`, `iri-string`, `mio`, `rustc-hash`, `unicode-segmentation`,
  `wasm-bindgen`, `zerocopy`, and others via `cargo update`).
- Normalized internal documentation link labels to human-readable text across troubleshooting and reference docs.

### Removed

- Removed the `managed` TURN mode (the third-party-cloud credential source) and its entire config surface — `turn.mode`, `turn.managed_provider`, `turn.managed_api_token` — along
  with the `TurnMode` type. TURN is now **self-hosted only**: when `turn.enabled`, the server self-mints coturn REST credentials locally from `turn.static_auth_secret` for a TURN
  server the operator runs, and never contacts a third-party cloud or uses external credentials. `managed` was only ever a STUN-only stub, so no working functionality is lost. The
  `[turn]` block is otherwise unchanged (`enabled`, `static_auth_secret`, `urls`, `stun_urls`, `credential_ttl_secs`), and because the config structs do not use
  `deny_unknown_fields`, a legacy config still carrying `mode` / `managed_*` keys continues to load (the stale keys are ignored). Updated `config.example.json`,
  `docs/configuration.md`, and `docs/deployment-turn.md` to describe the self-hosted-only model.

## [0.2.0] - 2026-02-24

### Changed

- Clarified protocol and guide documentation for player readying: `PlayerReady` is the canonical lobby-ready message, has no payload, and toggles ready/unready state per send.
- Updated MSRV from `1.87.0` to `1.88.0` and synchronized related configuration/documentation files.
- Updated production and development dependencies to latest compatible stable releases (verified 2026-02-15).
- Standardized dependency version requirements to minor-version form (for example, `1.0`) to allow safe patch updates.

### Added

- Added Architecture Decision Record (ADR) documentation scaffolding under `docs/adr/`.
- Added ADR index integration in `docs/README.md` and `docs/architecture.md`.

## [0.1.1] - 2026-02-23

### Changed

- Updated locked dependency patch releases and expanded CI, release, hook, and repository-policy validation.

## [0.1.0] - 2026-02-15

### Added

- Initial release of Signal Fish Server.
- Core WebSocket signaling server with in-memory state.
- Room creation, joining, and leaving with room codes.
- Lobby state machine (`waiting` -> `lobby` -> `finalized`).
- Player ready-state and authority management.
- Spectator mode and reconnection with token-based event replay.
- In-memory rate limiting and Prometheus-compatible metrics endpoint.
- JSON config file + environment variable configuration.
- Docker image support.
- Optional TLS/mTLS support via `rustls` (`tls` feature).
- Optional legacy full-mesh mode (`legacy-fullmesh` feature).

[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.18.0...HEAD
[0.18.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.17.0...v0.18.0
[0.17.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.16.3...v0.17.0
[0.16.3]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.16.2...v0.16.3
[0.16.2]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.16.1...v0.16.2
[0.16.1]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.16.0...v0.16.1
[0.16.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.14.0...v0.15.0
[0.14.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.13.0...v0.14.0
[0.13.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.9.2...v0.10.0
[0.9.2]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.5.2...v0.6.0
[0.5.2]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0
