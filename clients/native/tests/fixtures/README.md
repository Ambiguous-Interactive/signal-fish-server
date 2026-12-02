# Godot runtime controls

## Native Engine probe

Build the repository-owned JSONL probe before running the Godot driver:

```bash
cp clients/native/tests/fixtures/godot_reference_probe.rs clients/native/examples/godot_reference_probe.rs
cargo build --locked --manifest-path clients/native/Cargo.toml --example godot_reference_probe
rm clients/native/examples/godot_reference_probe.rs
```

Pass `clients/native/target/debug/examples/godot_reference_probe` to
`--native-reference-probe`. The driver at Godot client commit
`f3d3f8611e2c85290f222074da6d40807099e4ec` supports this probe without a patch.
Keep the driver, Godot, extension, server, and probe source and binary hashes
with each attempt. The probe supports the driver's existing text, binary,
batch, startup, signaling, close, removal, and snapshot commands.

`receive_rejected` records the exact Engine failure, physical generation,
channel label, and a transport snapshot taken before link removal. The frozen
failure includes the first failed limit, raw message size, and sampled backlog.
The snapshot includes current callback receipts, RTC channel counters, SCTP
admission counters, ICE/DTLS state, and outstanding send bytes per channel.
These samples are not atomic.
The Engine bounds all transport and send-debt queries with one 250 ms wait budget.
A timeout keeps local callback evidence and completed samples. It sets
`transport_snapshot_error=deadline_elapsed` and `transport_snapshot_stage`;
channel queries also name `transport_snapshot_channel`. Uncollected fields or
channel entries stay absent. A partial snapshot does not prove zero transport
activity or qualify gameplay. The probe does not start separate unbounded debt reads.
`closed` records physical closure separately with its own transport snapshot.
Its `observation` names the local callback (`callback_error`, `callback_closing`,
`callback_closed`), ended stream (`stream_ended`), or state query
(`observed_closing`, `observed_closed`, `state_unavailable`). These observations
do not identify a network cause. The Engine snapshot's `channel_closure` retains
the first observed label and reason for that physical generation. Later closures
do not replace it. A fresh physical link starts with no closure observation.
Snapshots taken after receive rejection return the retained pre-removal sample.
Receipt rows include `receive_boundary` at the first snapshot callback and
snapshot sequence 127 in each generation. Its marker keeps the actual first
sequence, including a missing prefix. A teardown sample can have no SCTP
association; these live samples preserve evidence before that state is removed.
The probe keeps the pinned bridge's existing event names.

Packet commands and each startup packet use `Engine::send_channel`.
They refuse new sends after observed required-channel loss, terminal connection
state, or receive refusal, even before the owner drains the terminal event.
The raw `Engine::channel` accessor remains available for diagnostics and closure.
Selection does not prevent a later loss; callers must still handle send errors.
Startup refusal stops the burst without exiting the owner loop or emitting
`startup_sent`. Queued receipts and terminal evidence still drain.
If a selected channel rejects a startup packet, the probe emits `startup_sent`
with the exact admitted `count`, `label`, and `startup_failure` error. A count
below 32 is a failed burst, not completion. This uses an event name that the
pinned bridge already accepts. It does not invent receive rejection or close the link.

Commands must not remove a rejected link ahead of its queued receipt events.
The probe queues those receipts before the terminal row.
It refuses further commands after rejection, except diagnostic snapshots.
It drops stale-generation events before classifying a failure.
One dedicated thread writes stdout. Each receipt keeps its Engine permit until
its row is flushed. A blocked reader must cause an explicit Engine budget
refusal instead of blocking the executor or moving payloads to an uncharged queue.
`probe_us` measures enqueue time. It does not measure stdout flush time.

Run the focused output contract checks with:

```bash
cargo nextest run --locked --manifest-path clients/native/Cargo.toml \
  --test output_e2e -E 'test(godot_reference_probe::tests)'
```

Use `--startup-burst --safe-receive --mixed-traffic --credit-transport webrtc`
with the pinned driver to require exact startup packets and reliable snapshots
in both physical generations. Add `--service-url` and `--service-rejoin` for
same-room service recovery. Set `SIGNAL_FISH_GODOT_PROFILE=stable` for stable
Godot engines; leave it unset for the intended one-millisecond profile. Keep
isolated and loaded attempts separate.
The historical #1244 prefix loss is attributed to the pinned-source connection
marker ordering gap recorded in `third_party/rtc/PATCH.md`. These controls do
not explain the #1264 event.

Check blocked stdout separately from a Godot runtime:

```bash
python3 clients/native/tests/fixtures/probe_output_control.py \
  --driver /path/to/godot/scripts/check-webrtc-reference.py \
  --probe "$PWD/clients/native/target/debug/examples/godot_reference_probe" \
  --output /path/to/new-output-directory
```

The control uses the pinned driver's JSONL bridge and two native probes.
Both offer roles exercise count and byte refusal. It holds receiver stdout,
requires observed sender channel closure, queues a snapshot command, then
resumes output. Every admitted reliable packet must appear with exact bytes,
sequence, label, and generation before one typed refusal. The retained snapshot
must still match after link removal. Packet totals may vary with pipe capacity;
the control compares exact receipts with the Engine's admitted total.
Each attempt retains the frozen probe, source hashes, event streams, sender
state, and a separate assessment. Do not reuse an output directory.

## Godot-offer service control (older driver)

Apply `godot-service-offer.patch` to Godot client commit
`988797b4c2f2a870b946870b59046ea5a5f1a297` in a separate checkout.
Use `git apply --unidiff-zero /path/to/server/clients/native/tests/fixtures/godot-service-offer.patch`.
The zero-context format preserves GDScript tabs without patch-context whitespace.
The patch selects an answering reference host and a Godot offerer.
It keeps early service signals until the native peer is paired, counts signals
from the start of each phase, and records the gameplay generation before departure.
It also samples the native transport when reliable snapshot chunk 127 arrives.

Copy the patched `tests/smoke/webrtc_native_reference.rs` into the server's
`clients/native/examples/godot_service_probe.rs`, then build it:

```bash
cargo build --manifest-path clients/native/Cargo.toml --example godot_service_probe
```

Use the Godot client's Python environment and existing native/Web prerequisites.
Start a local Signal Fish Server that accepts the `godot-reference` app, then run:

```bash
python scripts/check-webrtc-reference.py \
  --godot /path/to/Godot_v4.7.2-stable_linux.arm64 \
  --native-extension /path/to/addons/webrtc_native \
  --native-reference-probe /path/to/server/clients/native/target/debug/examples/godot_service_probe \
  --reference-revision session-554-admission-counters \
  --runtime all --offerer godot --safe-receive --mixed-traffic \
  --credit-transport webrtc --service-url ws://127.0.0.1:3536/v3/ws \
  --require-gameplay --output /path/to/new-output-directory
```

Run the Python command from the patched Godot checkout. Remove the copied Rust
example after building. Keep the output directory, including failed attempts.
The control requires all 128 exact reliable snapshots per direction and phase,
32 outstanding snapshots, mixed delivery modes, selected-packet retirement,
and a fresh room and physical generation. Snapshot bodies retain the original
1 KiB size. HTTP carries coordination markers only; service WebSockets carry signaling.

This fixture qualifies two-seat local sessions. It refuses `--service-rejoin`:
reference-host departure changes host selection and needs a separate role-history
control. Remote networks, larger meshes, and stable Godot lifetime behavior
remain tracked in server #1240 and
[Godot #355](https://github.com/Ambiguous-Interactive/signal-fish-client-godot/issues/355).
The historical Godot 4.3 missing prefix is attributed in server #1244. The
general driver and host-departure follow-up is
[Godot #444](https://github.com/Ambiguous-Interactive/signal-fish-client-godot/issues/444).

## Negotiated profile acceptance

The stable compatibility profile meets server #1240's delivery-settings
criterion. It creates the three reserved negotiated channels with SCTP IDs 1/2/3,
reliable and ordered delivery as documented, and no finite lifetime. Stable Godot
4.3, 4.4.1, and 4.7.2 ignore their own lifetime option because of the upstream
spelling error, so their observed channels have no finite lifetime. The `godot`
profile keeps the intended one-millisecond lifetime for repaired engines. See
[Godot #433](https://github.com/Ambiguous-Interactive/signal-fish-client-godot/issues/433)
for that separate upstream repair.

Current source passes all 24 `engine::profile_tests` controls. All five
`godot_profile` service histories run both profiles, so ten service sessions
cover a real server, mixed Godot-profile and reference seats, mixed gameplay,
late join, host election, and relay fallback. The stable-contract control fails
if a stable channel receives a finite lifetime or a different ID. A matched
gameplay control uses the actual created channels and asserts eight exact binary
receipts for each label in both offer roles.

Stable-profile runtime evidence at driver `f3d3f861` and probe SHA-256
`6eb01dc9a986980a6bed0a9dd16c06ed2b4dbfea4ffdf097bd01c4f813d7a184`.
Each run has two phases, exact 128 reliable snapshots per phase, both labels,
all three required channels retired, and remote closure. The independent
verifier checks the assessment and native JSONL channel settings:

```bash
python3 clients/native/tests/fixtures/verify_godot_profile.py \
  --assessment <run>/assessment.json \
  --native-jsonl <run>/native-reference.jsonl --profile stable
```

| Godot | Offerer | Assessment SHA-256 | Native JSONL SHA-256 |
| --- | --- | --- | --- |
| 4.3 native | Godot | `c426905f73c587c5d7d344e74e08f99c8bc3f848ed0f354272e17c2edba74bf3` | `ffcee3992809074c3a823429ae8df471d893cbacafdb02fccdae24e0cca4d8f2` |
| 4.3 native | reference | `966adde9aadf41b9eb2ef2e0a4652517299b38d513cc7c28adff60bd208a761f` | `59e534ec1551117d9f649078e2605be81791cba8bd9dc76fe6fff115d7572f17` |
| 4.7.2 native | Godot | `f6208961880ce1dcd76c17d4f2d80b00f669f985afaa1db06c03ec36313ef5d5` | `d61ab2346afb81c2b6643677b25bb1a1e67c60af7639cdf198a33f56dd1e4974` |
| 4.7.2 native | reference | `7483186804fee3b6d73cfee1f1b5557aa5b81d77107cfdea2f2c3e27b0c96514` | `b7f134ffe7000e07af6da1bd3114d5de1d7435e0014a2cd8cfcb079f7415222f` |
| 4.7.2 Web | Godot | `d91688f5b69b7082f66f3e6c7f41c5b2474173a1d702a6ad228b62f84adcf074` | `37072d01e5cc7db8cd633b37a9461fe2858658b57931e66ba0de6ac857767710` |
| 4.7.2 Web | reference | `b90a72ff7a8ea1c0cbf98ae51c4138995c737eec81e3e3349b8defe11cdda84d` | `6a44e937c4cf31fc6215d6b711c5083e4d0f9b84acf1db45896d574a51493dc8` |

All six runs pass the verifier. The verifier rejects a finite stable lifetime,
a wrong SCTP ID, a missing label, a missing snapshot receipt, an unretired
required channel, or an open remote link. Its regression tests pass with:

```bash
python3 -m unittest discover -s clients/native/tests/fixtures \
  -p 'test_verify_godot_profile.py'
```

The driver terminates the Godot and probe processes after gameplay, so its
`assessment_complete` flag is false with `process_returncode=-15`. The
independent verifier is the completion check for these runs; it checks the same
channel and gameplay gates directly. Raw files and all attempts remain in #1240.

The earlier runtime histories below cover the intended profile's Godot 4.3
native and Godot 4.7.2 native/Web, both offer roles, two physical generations,
every required channel closed by either seat, queued and selected packet
retirement, fresh-link recovery, service rejoin, observed UDP loss, and
reordering at driver `f3d3f861`. The channel-contract implementation is unchanged
since [PR #1242](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/1242).
Runtime evidence is in
[#1253](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/1253),
[#1255](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/1255),
[#1256](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/1256),
[#1257](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/1257),
and [#1258](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/1258).
Service evidence is in
[#1624](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/1624),
[#1627](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/1627),
[#1629](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/1629),
[#1632](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/1632),
and [#1634](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/1634).

Godot-offer host departure/rejoin, larger meshes, repaired-engine lifetime
runtime qualification, and remote networks remain outside this acceptance. They
stay tracked in [server #1240](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1240)
and [Godot #355](https://github.com/Ambiguous-Interactive/signal-fish-client-godot/issues/355),
[#433](https://github.com/Ambiguous-Interactive/signal-fish-client-godot/issues/433),
and [#444](https://github.com/Ambiguous-Interactive/signal-fish-client-godot/issues/444).
The historical Godot 4.3 missing prefix is attributed in server #1244.
Remote-network qualification is not claimed.

## Observed UDP loss

`webrtc_loss_control.py` wraps the Godot driver at
`f3d3f8611e2c85290f222074da6d40807099e4ec` (Godot PR #445).
It removes inline SDP candidates and selects one IPv4 UDP host candidate per
seat, replacing its address with a local relay. It retains candidate metadata and learns a Web mDNS endpoint
from its first UDP packet. Other local candidates are counted and omitted.
Each physical generation gets fresh sockets and a fresh loss budget.

After the native channel-open observation, the relay drops the requested number
of DTLS application datagrams of at least 1,000 bytes from each seat. STUN and handshake datagrams keep
flowing. `udp-loss.json` records original and observed endpoints, forwarded and
dropped totals, each dropped datagram's size, position, and monotonic time, and
relay errors.
The wrapper requires two generations and the exact drop budget in each direction.
Add `--reorders-per-direction 1` to hold the next large application datagram
until a later large application datagram from that seat arrives. The relay sends
the later datagram first, then releases the held bytes. Small application packets,
STUN, and handshake traffic continue to flow. Each reorder record retains both
receive positions, byte counts, and hold/release times. The held datagram is
released after one second if no later large datagram arrives; that path records
an error and cannot pass. Each generation must meet both direction budgets with
no held tail.
The normal driver still requires every reliable snapshot, credits, exact modes,
selected-packet retirement, required-channel closure, and fresh-link recovery.

Use the same server, probe, Godot, and Web prerequisites as above:

```bash
python /path/to/server/clients/native/tests/fixtures/webrtc_loss_control.py \
  --driver /path/to/godot/scripts/check-webrtc-reference.py \
  --drops-per-direction 1 \
  --godot /path/to/Godot_v4.7.2-stable_linux.arm64 \
  --native-extension /path/to/addons/webrtc_native \
  --native-reference-probe /path/to/native-probe \
  --runtime all --offerer both --safe-receive --mixed-traffic \
  --credit-transport webrtc --service-url ws://127.0.0.1:3536/v3/ws \
  --service-rejoin --require-gameplay --output /path/to/new-loss-output
```

Run the local socket controls with:

```bash
python -m unittest discover -s clients/native/tests/fixtures -p 'test_webrtc_loss_control.py'
```

This is a local loss and reordering control. It does not identify the encrypted
SCTP chunk in a dropped or reordered datagram. It does not establish the cause of
the historical Godot 4.3 prefix loss.
It does not qualify remote networks or repaired Godot packet lifetimes.

## Loss and reordering service result

Session 556 ran this control with one drop and one reorder per direction and
generation. Six final local Linux ARM64 pairings pass: Godot 4.7.2 native and Web, and
Godot 4.3 native, each with both initial offer roles. All 3,072 required reliable
snapshot receipts pass across 12 physical generations. The relay records 24 drops
and 24 reorder releases. Held datagrams are 1,101–1,113 bytes. No relay error or
held tail remains. The control keeps the original snapshot bytes, sequence checks,
32-credit window, mixed modes, selected-packet retirement, required-channel close,
and same-room rejoin checks.

All six final cases use the retained release server with SHA-256
`82dddf9125488a570943073b9f9cccbd706595c47030f31dd3abbc61d6717c68`.
The first Web Godot-offer attempt stopped before pairing because Chromium could
not create its temporary directory (`ENOSPC`). Its separate retry used a workspace
`TMPDIR` and passed. This launch failure is not a gameplay failure. Three initial
successful 4.7.2 cases used an existing debug server whose hash was not retained
before build-cache cleanup. Those attempts remain separate. Repeating those three
cases with the pinned release server passed. The repeated cases overlap a read-only
capacity-ledger audit. The runs do not establish isolated load or performance.

The driver remains pinned to `f3d3f8611e2c85290f222074da6d40807099e4ec`.
The native probe SHA-256 is
`777bc6c066e799001732d97021dea81f11569c0848de10c1257cccec040222fd`.
The final wrapper SHA-256 is
`255fd92df1d9be81bf9df77b900ea0c389921598388d749a64322a6664e18ec8`.
The initial four-cell attempt used wrapper SHA-256
`381072159236b1c6a880d6877a78f5cb5a6856a4f513ea777ccf0aebfdc774c1`;
its only difference is a Ruff line wrap, with the same Python syntax tree.
All six final cases use the final wrapper. Eight socket and verdict controls
pass. Disabling reordering or suppressing its fallback error makes them fail.

These results qualify the observed local encrypted-datagram fault boundary.
They do not identify reliable SCTP DATA inside the encrypted records or qualify
remote networks or corrected Godot lifetimes. The historical 4.3 missing prefix
is attributed in server #1244; Godot #355/#433 remain open for runtime
qualification.

## Sender expiry evidence

Initial `reference:<phase>:<label>` sends include `send_boundary`, sampled after
the successful enqueue. Its `sctp.last_enqueued_message` identifies the local
message, stream incarnation, SSN, ordering and captured reliability policy.
Compare its ID with `first_abandoned_message` and `last_abandoned_message` in
later live snapshots. IDs belong to one physical association; unordered SSNs
can repeat. Only first/last abandonment records are retained, so an absent ID
cannot exclude an intermediate abandonment. No message payload is retained.

`data_chunks_emitted` counts serialized SCTP DATA, including retries;
`data_chunks_retransmitted` counts the retry subset. These aggregate counters
prove neither UDP delivery nor per-message receipt. `messages_abandoned` counts
partial-reliability retirement once per message. A send row remains an enqueue
result. The extra samples can affect scheduling; retain source and binary hashes
and keep strict gameplay failures visible. This evidence does not attribute the
#1264 or Godot #458 failures; historical #1244 is attributed separately.

`transmission_selected=false` on an abandonment means no fragment was selected
for send before retirement. A true value also covers acknowledged fragment
prefixes; it does not prove packet emission or remote receipt.

The pinned driver's native profile can accept an absent initial unreliable
probe. Its `gameplay_passed` flag alone does not prove the strict initial-probe
requirement. Inspect `received` in both phase lists: each direction and physical
generation must contain both `reliable` and `unreliable`. Keep missing-initial
results failed even when the driver accepts finite loss. Preserve the original
assessment beside any independent verdict.

## Trial slot 1 Godot 4.3 prefix comparison

On 2026-11-15, server source `1f8638fd` ran four native Godot 4.3 controls for existing #1244.
Use the clean Godot driver at `f3d3f8611e2c85290f222074da6d40807099e4ec` and the probe build above.
Run the command below first without added CPU workers, then with four CPU workers.
Use a new output path for each condition. Stop those workers after the loaded condition.
The original host exposed 12 CPUs. This is a shared-host control, not proof of isolation.

```bash
python scripts/check-webrtc-reference.py \
  --godot /path/to/Godot_v4.3-stable_linux.arm64 \
  --native-extension /path/to/addons/webrtc_native \
  --native-reference-probe /path/to/current-probe \
  --reference-revision 1f8638fdf6d28b51bf3da4ed6027389d76c39d27 \
  --runtime native --offerer both --safe-receive --mixed-traffic \
  --startup-burst --credit-transport webrtc --chromium /path/to/chrome-headless-shell \
  --require-gameplay --output /path/to/new-output
```

Both offer roles pass both generations in both conditions. All 2,048 reliable snapshot receipts
and 512 startup receipts pass. Raw native JSONL independently preserves the exact 1,024 incoming
snapshot callbacks: each generation has sequences 0–127, reliable label, matching generation,
and the exact 1,024-byte body. The Godot-side direction retains the driver's exact receipt checks.
Every required-channel close and selected-packet retirement check passes.
Removing sequence zero or reversing the first two raw callbacks makes the artifact audit fail.
These in-memory negative controls do not modify the original attempts or production source.

The two driver invocations took 52.942 and 55.010 seconds. These are single observations,
including project import, not a performance comparison. No case was retried.
Godot is `4.3.stable.official.77dcf97d8`; the extension is the retained 1.2.2-stable fixture.
Chromium is `156.0.8078.4`, which differs from the historical Chromium 154.
No packet lifetime, receipt requirement, timeout, or production behavior changed.
This trial did not reproduce the historical failure or prove its cause, and it
does not qualify Web Godot or remote networks. A later pinned-source control
reproduced the captured eleven-packet prefix gap and attributed the mechanism
to the connection-marker ordering repair.

Issue #1244 retains the binary and assessment hashes. Raw attempts, manifest, and audit remain locally
under `progress/backlog-trial/slot-1/`. The trial roadmap links this bounded result separately from closure.
