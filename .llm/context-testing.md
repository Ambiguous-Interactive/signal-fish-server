# Testing Requirements

See [Core Testing Patterns](skills/testing/SKILL.md) and
[Testing Tools and Frameworks](skills/testing/references/tools-and-frameworks.md) for full methodology.

Use `python3 scripts/dev-storage.py run-scratch -- <command>` for disposable
local build, sanitizer, Miri, and tool-download experiments. It sets build and
temporary paths inside leased scratch. Do not add session-named target trees
or leave experiment trees in `/tmp`. Save durable evidence outside scratch.
See [storage maintenance](../docs/development/devcontainer-storage.md).

- Every feature/bugfix requires exhaustive tests (happy, negative, edge, concurrent, recovery)
- Data-driven/table-driven tests preferred for validation functions
- **Zero tolerance for flaky tests** -- every failure is a real bug to fix
  (full policy below: [Zero-Flakiness Policy](#zero-flakiness-policy-zero-tolerance))
- Test "the impossible" -- corrupted state, unknown message types, future compatibility
- Tests must pass: `cargo test --all-features` validates all changes before handoff
- Do not discard `tokio::time::timeout(...).await` results in async tests. For expected
  messages, unwrap/assert the timeout, stream, and frame result or use
  `tests/websocket_test_helpers` so failures report timeout/closed/error diagnostics.
  For expected silence, assign the timeout result to a named variable and assert it
  timed out.
- Do not discard `try_recv()` results in tests. Any statement-level use is
  rejected by `tests/async_timeout_policy_scan.rs` — including
  `let _ = rx.try_recv()`, a bare `rx.try_recv();`, `while`/`if` conditions,
  and even `assert!(rx.try_recv().is_err())` or
  `matches!(rx.try_recv(), ...)`. Bind the result to a named variable first,
  then assert the exact expected state, for example:
  `let unexpected = rx.try_recv(); assert!(matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)), "...")`.
  Distinguish empty channels from disconnected channels: keep a sender clone
  alive when the assertion means "nothing was enqueued", or assert
  `Disconnected` explicitly when closure is the expected state. Assert each
  expected setup message by type/content, or use an explicit helper
  that distinguishes empty channels from disconnected channels. These
  scanners run in hosted CI's Nextest lane and via `scripts/dev-loop.sh
  --changed`; scoped `--lib` runs never execute them.
- Test code must fail **loudly**. An error logged with `tracing::error!` must never
  be followed by a silent `return;`/`return Ok(());` (which lets CI pass while the
  setup/exchange actually failed). Use `panic!`/`assert!`/`.expect()`, or make the
  helper return `Result` and propagate with `?` (the wrapper panics on `Err`).
  Enforced repo-wide by `tests/loud_test_failures_scan.rs` — a `syn`-AST scan,
  self-tested with flags/allows fixtures, mirroring `tests/async_timeout_policy_scan.rs`
  (covers bare and `if`/`match`-guarded silent returns; `eprintln!` skip-notices are
  intentionally exempt).
- Cross-platform fixtures must not rely on OS defaults or immediate state
  transitions. Clamp socket send/receive buffers explicitly for backpressure
  tests; warm first-use runtime, mutex, static, and scheduler state before
  measured allocation regions; and retry documented transient client responses
  (for example `PLAYER_ALREADY_CONNECTED`) only through a bounded helper with a
  deterministic paused-time control.
- Opt-in runtime or feature modes need a retained test matrix with the mode
  enabled; compiling a feature is not coverage. Scheduled-only lanes (macOS,
  Windows, Miri, AddressSanitizer) need path-filtered PR smoke or a tracked
  exposure when a change touches their risk area.
- Custom parsers and record-layer state machines need fuzz or randomized
  differential coverage over truncation, fragmentation, and boundary inputs.
  Mutation and sanitizer gates only cover the modules and oracles they actually
  run.
- For ordered protocol flows, read and assert the exact next message at each step.
  Avoid matchers that skip nonmatching `ServerMessage`s when stale or unexpected
  frames would indicate a broken test setup; assert no pending messages at phase
  boundaries when backlog would affect later checks.
- When asserting that a raw JSON wire frame omits a field, parse the frame and
  inspect the exact JSON path (for example `/data/ice_servers`) instead of using
  string containment. Whole-frame substring checks can be false positives when
  payloads include nested messages such as `Reconnected.missed_events`.
- When asserting ordered composition from multiple sources (for example static
  `session.ice_servers` followed by `[turn]`-derived STUN/TURN entries), use
  source-distinguishable sentinel fixture values and assert the exact ordered
  sequence. If a test relies on defaults, add a fixture invariant so a future
  default/static value collision fails before it weakens the ordering assertion.

## Test Source Placement

New unit tests belong in repository-only `src/**/*_tests.rs` files declared
with `#[cfg(all(test, signal_fish_repository_tests))]` and `#[path = "..."]`,
or in `tests/`. Do not add inline `#[cfg(test)] mod tests { ... }` blocks to
shipped `src/` files. `tests/package_contents_tests.rs` ratchets shipped inline
test modules at zero and fails when one is added. `Cargo.toml`, `build.rs`, and
`tests/package_contents_tests.rs` must list every repository-only test module.
The package guard also resolves every test-gated out-of-line `mod` declaration
in shipped `src/` files, including `#[path]` and default child paths, so a
custom file name must be listed in `REPOSITORY_ONLY_TEST_MODULES`; the
repository ownership check requires the matching Cargo include exclusion.

## Zero-Flakiness Policy (zero tolerance)

A **flaky test** is any test whose pass/fail outcome can change without a change
to the system under test — it depends on timing, ordering, scheduling, resource
contention, available CPU/ports, wall-clock, randomness, or test-execution order.
**A flake is a bug** (in the test or in the system), and this repository has
**zero tolerance** for them.

**Non-resolutions (forbidden).** None of these "fix" a flake — they hide it:

- Re-running until green, or relying on "it passes on retry".
- "It passes in isolation / on my machine" — a test that only passes when not
  contended is flaky. Every test MUST pass deterministically under BOTH
  `cargo nextest run` and a raw, **oversubscribed** `cargo test --all-features`
  (more concurrent tests than cores), because CI and developer machines run
  loaded.
- Adding nextest `retries`, `#[ignore]`, sprinkling `sleep`, or loosening an
  assertion to "make it pass".

**Resolution (required) — root-cause the non-determinism and eliminate it:**

- Replace fixed `sleep`s with **condition polling against a generous deadline**
  (a ceiling, not an expected wait): poll the actual readiness/state, return the
  instant it holds. Generous ceilings only bite under pathological load and do
  not slow the happy path.
- No ordering assumptions on concurrent producers; assert exact sequences or use
  the deadline-driven helpers in `tests/websocket_test_helpers` (never silent
  drains).
- **Resource-heavy / process-spawning / port-binding tests** (e.g. the
  multi-process suites that spawn the real server binary) must be (a) isolated
  from concurrency contention so a loaded runner cannot CPU/port-starve them past
  a deadline — use a nextest **test-group** with a bounded `max-threads`
  (`.config/nextest.toml`), not retries — and (b) written with
  saturation-tolerant ceilings (readiness/connect/message deadlines large enough
  that a starved-but-progressing process still completes). Allocate a unique
  ephemeral port / temp dir / id per test; never share mutable global state.
- No `Math.random` / `Instant::now`-derived values in assertions; pin fixtures.

## Cross-task identity and bounds in test oracles

An oracle that validates recorded events from many tasks (reconnect
timelines, session ledgers) must not resolve identity or bounds through
lookups whose correctness depends on another task's scheduling order:

- Resolve identity against state recorded at END of run (a complete table
  written once), never against a mid-run shared map another task may not
  have populated yet. A wrong fallback guess is worse than a loud fault:
  it silently attributes events to the wrong stream. Missing identity must
  invalidate loudly.
- Distinguish server-enforced bounds from derived bounds. A bound the
  SERVER enforces (a watermark it gates its own queue against) makes a
  violating arrival a contract break; a bound the TEST derives (from send
  times, arrival counts) is bookkeeping only — it bounds what is owed and
  must never classify a legal arrival as a violation. Cross-task recorded
  timestamps can invert by a scheduling step, so derived bounds must err
  in the direction that cannot false-fail a healthy run.
- A finished stream (its sender moved on) owes nothing further: skip it in
  completeness validation, keep counting its arrivals as evidence, and
  still flag new arrivals on it as violations.

## Injectable time (clock convention)

Production time-driven logic must stay deterministic to test. Server code uses
exactly two sanctioned patterns; both are pinned by `tests/clock_source_scan.rs`:

1. **Async decision logic uses `tokio::time::Instant`** (not
   `std::time::Instant`), so tests run under
   `#[tokio::test(start_paused = true)]` and drive time with
   `tokio::time::advance(...)` — virtual time, no sleeps. This is the default
   for anything the async runtime schedules (deadlines, reapers, leases,
   batching windows).
2. **Sync decision logic reads the clock only in a thin public wrapper** that
   delegates to an `*_at(..., now: Instant)` / `record_at(..., now)` variant;
   tests call the injected variant with explicit timestamps (e.g.
   `src/auth/rate_limiter.rs`, `src/websocket/upgrade_rejection_log.rs`,
   `src/websocket/metrics.rs`).

Sanctioned exceptions (allowlisted in the scan guard): the **absolute
epoch-ms drain deadline** in `src/server/shutdown.rs` (clients see absolute
millisecond timestamps, so the wall clock is the point; the reads sit behind
thin wrappers over `*_since` injected variants; monotonic shutdown logic uses
tokio time) and **test-module timing loops** (`src/main.rs`,
`src/coordination/mod.rs`, pinned to each file's test module by the guard).
Do not introduce a new std clock read in production decision paths — extend
the injected-seam pattern instead. Do not add `#[cfg(test)]` constructor
overrides (window/duration shrinking) to fake time control; they hide the real
timing behavior the tests claim to cover. When a seam helper lives in a
packaged `src/` file but its callers live in a repository-only `*_tests.rs`
module, gate every piece of it (fields, hooks, methods)
`#[cfg(all(test, signal_fish_repository_tests))]` — plain `#[cfg(test)]`
turns into dead code in the packaged crate's `-D warnings` verifier build
(see the packaging pitfall in
[Documentation and CI Pitfalls](context-docs-and-ci-pitfalls.md)).

Scope note: the guard pins `std` clock sources. `chrono` wall-clock reads
(`Utc::now()` / `Local::now()`) are pinned by the same guard file's chrono
rule (#498): every production-region chrono read must be (1) classified at
the site with a `Wall clock (durable record):` / `Wall clock (embedder
convenience):` comment — absolute-time semantics by design, e.g. reconnection
token mints, room lifecycle stamps, TURN credential expiry clients see,
snapshot/gauge stamps — or (2) `converted`, meaning the decision itself runs
on monotonic tokio time or an injected `*_at(..., now)` seam. A new
unallowlisted production chrono read fails
`server_src_reads_chrono_time_only_through_documented_or_injected_seams`;
add new wall-clock decision logic only by extending the injected-seam or
monotonic patterns, never by growing the allowlist without a sound reason.
Boundary convention: each seam pins its own boundary explicitly in a test —
claim/prune-style windows expire **inclusively** (`>=` closes the window /
`<` is still inside; rate-limiter and cleanup-claim timelines), while
freshness/expiry predicates that must not flip early (`is_expired_at`,
the dashboard staleness gate, token expiry) use strict `>` and survive at
the exact boundary.

**If a flake cannot be eliminated conclusively in the same change**, it is
**never left silent**: record it in `PLAN.md` with (1) the observed symptom and
exact reproduction conditions, (2) the root-cause hypothesis, (3) the mitigation
applied so far, and (4) the remaining research/fix items — and keep it open until
it is closed deterministically. A "known flaky" test without a tracked PLAN item
is a policy violation.

**Runner settings.** `.config/nextest.toml` sets `retries = 0` (implicitly — no
`retries` key) on purpose; do not add blanket retries. Use
`[[profile.*.overrides]]` + `[test-groups]` for per-test concurrency isolation
of resource-heavy tests instead.

**CI job timeouts are a flake source too.** A too-tight `timeout-minutes` on a
slow job cancels a healthy-but-loaded run, which is non-determinism by the same
definition above. This is why the mutation-testing shards keep a timeout _floor_
(generous headroom over the measured per-shard wall-clock) rather than the
tightest value that "usually" passes. See
[Mutation Testing Performance](skills/mutation-testing-performance/SKILL.md) for the
feasibility contract and `MUTPERF-001` in `PLAN.md`.
