# Development

Use the [development roadmap](development/roadmap.md) to select existing issues and record acceptance.

Guide for building, testing, and contributing to Signal Fish Server.

Use the [devcontainer storage guide](development/devcontainer-storage.md) to measure disk use, run disposable experiments, and maintain host storage.

The [production correctness audit](development/production-correctness-audit.md) records reviewed contracts, reproducible findings, and the remaining audit work.

## Internal refactors without release notes

Release notes describe changes users can observe. For a behavior-preserving refactor or internal source instrumentation, add or update `.github/internal-refactor.json` in the same
change:

```json
{
  "base": "<full merge-base commit id>",
  "reason": "Move unchanged decisions into a shared private module for verification.",
  "files": [
    {
      "path": "src/example.rs",
      "before": "<git blob id at base>",
      "after": "<git blob id after refactor>"
    }
  ]
}
```

Use `git merge-base origin/main HEAD` for the base and `git rev-parse BASE:src/example.rs` for an existing before blob. Use `git hash-object -- src/example.rs` for the worktree
after blob, or `git rev-parse :src/example.rs` for the staged (index stage 0) after blob. Use the staged command when the index differs from the worktree. A new file has `"before":
null`; a removed file has `"after": null`. Each entry must change content. The declaration accepts at most 32 regular files and no path aliases.

Review the rationale and exact source diff in the PR. Hashes establish which change was classified; they do not establish semantic equivalence. Do not use this declaration for
user-visible changes. Keep such changes in the changelog.

For allocation probes in shared server source, review both the measurement helper and its call sites. Confirm that the `allocation-tracking` feature guards the probe and that
gameplay behavior stays the same. Bind the exact blobs from the probe-only review. Use the same process for changes confined to mutation testing in `.cargo/mutants.toml`.

The staged hook checks index blobs; its `-Worktree` preflight checks disk content. Hosted checks require after blobs to match the checked-out comparison commit. The declaration
base must equal or precede the comparison merge base. An older base is valid only when every declared path has the same blob at both bases. Update the declaration after edits or
rebases that change those blobs. An unchanged declaration is historical and never exempts a later change.

Both checks use `scripts/hooks/internal-refactor.ps1`. To inspect local classification, run:

```bash
pwsh -NoLogo -NoProfile -NonInteractive -File scripts/check-internal-refactor.ps1 -Mode Worktree
```

## Prerequisites

- Rust 1.94.0 or later (see `rust-version` in `Cargo.toml`)
- No system libraries required for the default build

Node.js 22 runs the browser installer fixture tests. These tests return with a skip message when Node.js is absent from a local Rust-only setup. CI installs Node.js and treats its
absence as a failure.

### CI Tooling Parity

The devcontainer is expected to include the same core CLI tooling used by CI, pre-commit support scripts, and local test workflows, including:

- `yq` (YAML code-block validation)
- `taplo` (TOML code-block validation)
- `rg` / ripgrep (search tooling)
- `fd` (modern file discovery)
- Docker CLI support in VS Code devcontainers
- Latest native Codex, Claude Code, and OpenCode terminal clients, plus Nanocoder
- GitHub and Z.AI MCP servers for every supported coding-agent frontend

To keep rebuilds reliable on Windows + WSL + Docker Desktop and avoid known DNS failures in the feature install path:

- `.devcontainer/devcontainer.json` keeps `docker-outside-of-docker` configured with `"moby": false`.
- `.devcontainer/Dockerfile` installs heavy cargo tools via `cargo-binstall`.
- `.devcontainer/post-create.sh` skips `cargo check --all-features` warm-up by default for faster startup. Set `SIGNAL_FISH_WARM_CARGO_CHECK=1` to enable it.
- Agent CLIs use one durable `${devcontainerId}-agent` volume. `post-create` installs missing native tools; `post-start` performs only an offline health check. Set
  `SIGNAL_FISH_SKIP_AGENT_REFRESH=1` to skip the health check in a constrained environment, or `SIGNAL_FISH_AGENT_AUTOUPDATE=1` to opt into the locked updater at launch.
- See [Agent CLI installation](development/agent-cli-install.md) for the native channels, symlink layout, and update/rollback commands.

Global npm packages use `/home/vscode/.npm-global`, owned by `vscode`. Run `npm install --global <package>` directly; do not use `sudo`. The root and browser-client `node_modules`
named volumes are also initialized for the `vscode` user, so ordinary local `npm install` commands need no `sudo`.

Before opening a fresh clone, create `.env.local` in the repository root. An empty file is sufficient if you do not use authenticated MCP servers. For MCP access, add
`GITHUB_PERSONAL_ACCESS_TOKEN` and `Z_AI_API_KEY` using Docker env-file syntax: one unquoted `KEY=value` per line, without `export`. The file is gitignored and excluded from the
Docker build context. CI creates an empty file before starting its test container.

The devcontainer imports this file for GitHub and other environment consumers. Z.AI additionally reads the repository `.env.local` **at each MCP startup**, with file values taking
precedence over inherited `Z_AI_API_KEY`. Missing files or missing keys fall back to the environment; an explicit empty key fails closed. The launcher accepts dotenv quotes and
comments without executing shell code. For Docker compatibility, keep entries unquoted when using the devcontainer. Restart Z.AI MCP servers after editing the key; no container
rebuild is needed.

All supported frontends use `.devcontainer/zai-mcp.mjs` over stdio. Vision runs the preinstalled binary; the remote servers use the MCP SDK bundled with the installed Vision
package for HTTP sessions and SSE. There is no startup download. Claude Code, Nanocoder and OpenCode resolve the launcher from the project root; VS Code uses its workspace path and
Codex gets an absolute path during setup. Codex setup migrates only repository-marked entries and preserves custom tables. For an existing container, apply the migration once with:

```bash
python3 .devcontainer/configure-zai-mcp.py "${CODEX_HOME:-$HOME/.codex}/config.toml"
```

Restart the affected MCP servers or agent after migration. Never paste keys into bug reports or committed config.

```bash
python3 scripts/check-zai-mcp.py --live
```

This defaults to `.env.local`; `--env-file PATH` selects another file. Without `--live`, it makes no network requests. The live check uses the same launcher as frontends and checks
initialize, initialized notification, and list-tools without invoking search or vision tools.

The startup RCA identified a credential-loading gap: Docker's env-file import was a creation-time snapshot: editing `.env.local` could leave GUI agents and terminals with stale or
empty credentials. Native remote configurations relied on those inherited values, and the old diagnostic stopped before the notification failure reported by Codex. The inherited
key matched `.env.local` during this investigation, so missing credentials do not explain the reported failure in this session. That key passed the complete direct HTTP handshake
and all four shared launcher checks; the original frontend transport failure was not independently reproduced. The shared launcher removes both the stale environment dependency and
frontend-specific HTTP handling. A valid key and Z.AI account access remain required.

Validate parity at any time with:

```bash
bash scripts/check-tooling-parity.sh

```

Run full CI configuration validation (including tooling parity) with:

```bash
bash scripts/validate-ci.sh

```

## Building

### Debug Build

```bash
cargo build

```

### Release Build

```bash

cargo build --release

```

Optimized and stripped for production.

### PGO Release Build

A profile-guided (PGO) build cut server CPU per receipt by 14-25% on
c6g.large and c6i.large (issue #1931, in
[the JSON and I/O evaluation](development/json-io-evaluation.md)). Train the
profile on a native host of the target, then build with it:

```bash
scripts/pgo-train.sh x86_64-unknown-linux-gnu pgo/x86_64.profdata
scripts/pgo-build.sh pgo/x86_64.profdata --locked --release \
  --features tls,core-runtimes --target x86_64-unknown-linux-gnu
```

Build with the features of the release. `Cargo.toml` names them in
`[package.metadata.signal-fish-release]`, and
`scripts/release-binary-features.sh Cargo.toml` prints them as Cargo arguments.

`pgo-train.sh` needs the `llvm-tools-preview` rustup component, `curl` and
`jq`. It runs the capacity runner cells C2, C4 and C16 of issue #1921 against
an instrumented server, first with `server.core_runtimes` off and then with it
on. That server listens on port 3536 with authentication
off, so run the script where other machines cannot reach that port. The
runner's test build also writes a test build of the server to
`target/release/`, so build again before you use that binary.

`pgo-build.sh` runs `cargo build` with `-Cprofile-use`,
`-Cllvm-args=-pgo-warn-missing-function` and
`-Cllvm-args=-no-pgo-warn-mismatch-comdat-weak=false`. It fails when the
profile does not cover the server crate. A profile matches only a build with the same source,
target, rustc release, and build host architecture. Cargo mixes the host of
the build scripts and proc macros into every crate's symbol names, so a
profile trained on an aarch64 host does not match an aarch64 build
cross-compiled on an x86_64 host. Train again for every release.

The `PGO Profile` workflow (`.github/workflows/pgo-profile.yml`) trains two
sets of profiles on GitHub-hosted x86_64 (`ubuntu-latest`) and aarch64
(`ubuntu-24.04-arm`) runners:

- `pgo-profile-<triple>`, for binaries built natively with the pinned
  toolchain;
- `pgo-image-profile-<triple>`, for the amd64 and arm64 images. The Dockerfile
  builds the instrumented servers (`--build-arg PGO_GENERATE=1 --target
  binary`) on an x86_64 runner, like the release image, and the native runners
  train them with `PGO_TRAIN_SERVER`. An image build uses the profiles when
  they are passed as the `pgo` build context
  (`--build-context pgo=<directory of <triple>.profdata>`), and fails when a
  profile does not cover the server.

Start the workflow by hand, or call it with a `source_revision`. A dispatch
with `verify` also builds the binaries and the images with the new profiles.

`release.yml` calls the workflow for every release. The Linux x86_64 and
aarch64 binaries build natively with `scripts/pgo-build.sh`, the amd64 and
arm64 images get the image profiles as the `pgo` build context, and the
release attaches both sets of profiles. A source without training support
builds generic artifacts.

### With Optional Features

```bash
# TLS support
cargo build --features tls

# TLS with the aws-lc-rs crypto provider compiled in (experiment #2041; needs a
# C compiler). Select it with security.transport.tls.crypto_provider=aws-lc-rs.
cargo build --features tls-aws-lc-rs

# One more thread for each CPU, for larger rooms (#2021; Unix only). Release
# builds have this feature. Turn it on with server.core_runtimes=true.
cargo build --features core-runtimes

# Legacy full-mesh mode (UNAUTHENTICATED, unguarded; local interop testing only,
# never expose to the public internet)
cargo build --features legacy-fullmesh

# All features
cargo build --all-features

```

## Running

### Development

```bash

cargo run

```

### Validate a Custom Config

```bash
# The server automatically loads config.json from the working directory.
# -c is the short form of --validate-config: validate and exit without serving.
cargo run -- -c

```

To serve after validation succeeds, run `cargo run` without `-c`. Configuration file selection is automatic; `-c` does not accept a path argument.

### Validate Config

```bash

cargo run -- --validate-config

```

### Print Resolved Config

```bash

cargo run -- --print-config

```

## Testing

### Fast Local Iteration

Run the owning target during edits:

```bash
scripts/dev-loop.sh <test-name> --clippy
```

The development and CI Cargo profiles optimize the `syn` and `proc-macro2` dependencies used by source-policy tests. The server stays unoptimized. Changing these parser settings
causes one dependency rebuild; later scoped runs reuse it and check the same source inputs.

The editor keeps automatic save checks off so a full Clippy sweep cannot hold Cargo's build lock during scoped agent checks. Editor analysis and completion stay enabled. Use the
Rust Analyzer `Run flycheck` command for a manual full editor check, or set `rust-analyzer.checkOnSave` to `true` in the workspace settings. See [Rust Analyzer
configuration](https://rust-analyzer.github.io/book/configuration).

Before publication, run `cargo fmt` and `cargo clippy --all-targets --all-features -- -D warnings` once. Hosted CI runs the full test suites. The commands below are for full
verification or focused failure reproduction.

### Run All Tests

```bash

cargo test

```

### Test with All Features

```bash

cargo test --all-features

```

### Run Specific Test

```bash

cargo test test_room_creation

```

### Test with Output

```bash

cargo test -- --nocapture

```

### Integration Tests

```bash

cargo test --test integration_tests

```

### E2E Tests

```bash

cargo test --test e2e_tests

```

## Linting

### Format Check

```bash

cargo fmt --check

```

### Apply Formatting

```bash

cargo fmt

```

### Clippy (Default)

```bash

cargo clippy --all-targets -- -D warnings

```

### Clippy (All Features)

```bash

cargo clippy --all-targets --all-features -- -D warnings

```

### Markdown Linting

Check markdown files for formatting issues, missing language identifiers, and inconsistencies:

```bash

./scripts/check-markdown.sh

```

Auto-fix markdown issues where possible:

```bash

./scripts/check-markdown.sh fix

```

Common markdown linting rules enforced by CI:

- **MD040**: All code blocks must have language identifiers (e.g., ` ```bash ` not just ` ``` `)
- **MD046**: Use fenced code blocks consistently
- **MD013**: Lines should not exceed 180 characters (except tables)
- **MD044**: Proper capitalization of technical terms (JavaScript, GitHub, WebSocket, etc.)

See `.rumdl.toml` for the complete rule configuration.

### Spell Checking

Check for typos in code and documentation:

```bash

typos

```

Technical terms that are commonly flagged as typos are configured in `.typos.toml`. If a legitimate technical term is flagged, add it to the `[default.extend-words]` section.

## Benchmarks

For the correctness-first ARM campaign, use the [audit and experiment ledger](development/arm-capacity-audit.md). It records subsystem coverage, measurement controls, and the next
runner contract.

```bash

cargo bench

```

View results in `target/criterion/report/index.html`.

Measure steady-state heap traffic in the protocol-v3 relay fan-out and classified outbound queue:

```bash

cargo bench --locked --bench relay_allocations --features allocation-tracking

```

The allocation harness uses a warmed current-thread runtime, prebuilt shared payload, and warmed classified queues to isolate coordinator routing, fan-out, and enqueue costs.
Recipient snapshots and any actually-backpressured wait set are rebuilt inside each measured call; healthy recipients must resolve through the synchronous queue fast path, and the
benchmark fails above four allocation operations per relay plus one fixed operation for the complete 4,096-relay sample. The harness excludes the inbound handler's stamp and
message construction and its outer builder allocation. It repeats each sample five times and fails if the samples drift or if the attempt, enqueue, and receiver-drain ledgers do
not prove every expected delivery. Its allocator uses sequentially consistent counters, so its output is an allocation baseline, not a latency benchmark; use the ordinary Criterion
benchmarks for timing.

Measure the complete ingress-to-wire projection across frozen-v2 raw binary, protocol-v3 JSON and MessagePack, and mixed-format recipient cohorts:

```bash

cargo bench --locked --bench relay_serialization_allocations --features allocation-tracking

```

This required CI benchmark checks five identical samples per 2-, 8-, and 16-player cell. It proves exact wire digests, codec-operation counts, delivery ledgers, queue drainage, and
allocation-operation, reallocation, and allocated- byte ceilings. When projection work repeats within a relay's recipient set, it uses one 472-byte lazy frame cache;
single-recipient, non-repeating, and frozen-v2 raw-passthrough relays do not allocate it.

Measure the production inbound text-frame decode (parse, payload size, drop) on a frozen corpus:

```bash

cargo bench --locked --bench client_message_parse_allocations --features allocation-tracking
cargo bench --locked --bench client_message_parse --features allocation-tracking

```

The corpus is `benches/fixtures/client_message_parse_corpus.tsv`. Both benches check its SHA-256 and each case's parse result before they measure. The allocation bench is a required
CI gate: it parses on the production path of a connection without token binding, checks five identical samples per case, and fails above the per-case operation,
reallocation, or byte ceiling. The Criterion bench reports time per parse and frame bytes
per second. Its `client_message_parse` group times the typed parse, and its `client_message_parse_raw` group times the production path of a connection without token
binding, where `GameData` takes the fast relay parse (#1929). Record parser changes in
`docs/development/json-io-evaluation.md`.

Compare SIMD JSON parsers with serde_json on the same corpus (#1930):

```bash

cargo bench --locked --bench json_parser_bakeoff_allocations --features json-bakeoff
cargo bench --locked --bench json_parser_bakeoff --features json-bakeoff

```

The `json-bakeoff` feature adds sonic-rs and simd-json for these two benches only. Both check that every parser arm decodes every corpus frame as production does before they
measure. `json_bakeoff_typed` times the typed parse with serde_json, sonic-rs and simd-json (with a fresh frame copy, and with reused buffers). `json_bakeoff_relay` times the
production relay path with serde_json and with sonic-rs. The allocation bench prints the allocation operations and bytes per parse of each arm and sets no ceiling.

Enforce deterministic production instruction counts with Callgrind (#2181):

```bash

python3 scripts/check-callgrind-ceilings.py

```

The required `Callgrind Instruction Ceilings (x86_64)` and `Callgrind Instruction Ceilings (aarch64)` CI jobs run this command on pinned Ubuntu 24.04 runners. It builds
`benches/relay_instruction_counts.rs` with `[profile.callgrind]` (release codegen, symbols,
`debug = 0`), compiles a small `getrandom` shim into a temporary directory so randomized hash seeds cannot change map probe paths, and runs Valgrind Callgrind over the full
process. It reads the inclusive instruction cost of the exactly one recorded call to the workload's measurement function, so collection cannot pause inside the workload.
The parse workloads use the frozen `client_message_parse_corpus.tsv` through the typed and raw production parsers. The relay workloads run the production fan-out, projection,
and serialization fixture over 16 relays in an 8-player room for frozen v2 JSON binary, v3 JSON text, and mixed MessagePack source cohorts. Each workload runs twice; the two
instruction counts must match exactly, the measurement function must have exactly one complete call, and the workload ledger must match its checked-in marker. The script also
strips Cargo profile and compiler-flag override variables and pins the checked-in `[profile.callgrind]` values before building, so host Cargo config cannot change codegen.
It compares the count with
`benches/fixtures/callgrind_ceilings.json`, which stores the exact baseline and a 20 percent ceiling per architecture, libc and Valgrind environment, and toolchain.

The gate pins Rust 1.94.0, the `[profile.callgrind]` settings, Valgrind 3.19 or later, and Linux `aarch64` or `x86_64`. Baselines record Ubuntu 24.04 (glibc 2.39,
Valgrind 3.22) on both architectures for CI and Debian 12 (glibc 2.36, Valgrind 3.19) on both architectures for the devcontainer. Checks and refreshes select only the baseline
for the current libc and Valgrind version. The devcontainer installs Valgrind; on Debian or Ubuntu hosts run `sudo apt-get install valgrind` if it is missing. Counts move with
toolchain, profile, architecture, libc, Valgrind version, fixture input, or production codegen, so ceilings are not portable to another host setup. To inspect a failure, keep the
raw profiles with:

```bash

python3 scripts/check-callgrind-ceilings.py --only relay_v3_json_text --keep-callgrind /tmp/callgrind

```

An over-ceiling result means a measured production path added material instruction work. Confirm the source change before updating the baseline. After an intended codegen or
fixture change, and on each supported architecture, environment, and toolchain, refresh the checked-in baseline with:

```bash

python3 scripts/check-callgrind-ceilings.py --refresh

```

Review the JSON diff and commit the new baseline with the source change that moved it. `--refresh` updates only the current architecture and matching libc/Valgrind environment; it
adds a matching entry when none exists and preserves other environments. If a fixture marker changes, it clears that workload's baselines for other architectures so they cannot
keep stale ceilings; refresh each architecture and environment before merging. After a Rust toolchain upgrade, update the `toolchain` field in
`benches/fixtures/callgrind_ceilings.json` and the toolchain pin in `scripts/test_check_callgrind_ceilings.py` before running `--refresh` on each architecture and environment.
`--refresh` builds the current checkout with the pinned toolchain and cannot be combined with `--binary`. For an intended relay fixture change that changes wire bytes, review the
new frames, update `expected_wire_digest` in `benches/relay_instruction_counts.rs`, then run `--refresh`. Do not raise a ceiling to hide an unrelated regression. These instruction
gates are separate from, and do not replace or weaken, the required allocation ceilings above.

The ignored real-WebSocket saturation diagnostic retains the exact 16-player rates used for release-profile comparisons without adding them to default CI:

```bash

cargo test --release --locked --all-features \
  --test sixteen_player_matrix_e2e \
  sixteen_player_relay_saturation_diagnostic_preserves_exact_delivery \
  -- --exact --ignored --nocapture --test-threads=1

```

It runs 960 and 1,920 messages per second per sender, validates the complete delivery ledger, and prints throughput, latency, backpressure, and RSS observations. Compare revisions
on the same idle machine in alternating order; the output is diagnostic rather than a portable capacity threshold. When the base revision predates this named test, apply only the
harness diff to its clean worktree before building so both binaries execute identical inputs:

```bash

base_worktree=/path/to/clean/base-worktree
git diff 875057d -- tests/sixteen_player_matrix_e2e.rs |
  git -C "$base_worktree" apply -

```

Do not interpret a zero-test filter result from the unmodified base as a comparison run.

Hosted-runner timing policy is measured separately by the `Relay Timing Observations` workflow. Its daily/manual matrix runs five complete all-feature clean-grid repetitions in a
dedicated process on Linux, Windows, and macOS, keeps every delivery, conformance, zero-backpressure, and zero-eviction oracle, but deliberately does not gate the observed wall
clock. Each job retains raw output, one JSONL row per completed cell, and an explicit attempt manifest for 30 days, the repository's configured maximum, including RED-run
artifacts. At the nominal daily cadence, that covers the 20-allocation cohort plus a 10-day audit margin. Because missed or delayed schedules can stretch the cohort, maintainers
audit it incrementally and download an attempt before its artifact expires when collection will exceed 30 days. Records identify the event, attempt, commit, exact Rust toolchain,
workload schema, runner image, and completion state.

Issue #274's platform decision uses the first 20 consecutive scheduled, first-attempt allocations per operating system after `relay-clean-v1` lands (100 requested observations per
cell). Manual, pull-request, and rerun samples are diagnostic only. The GitHub workflow-run ledger is the denominator: a RED, cancelled, missing-artifact, incomplete,
different-toolchain, or different workload-version attempt invalidates that enablement cohort instead of being dropped in favor of a later green run. A replacement cohort requires
a documented cause and a new workload version before collection restarts.

The dedicated-process observations may justify only an equivalently isolated, all-feature PR timing job; they cannot set a threshold for the concurrently loaded broad Nextest job.
The current 250 ms ceiling is a candidate for that isolated job only if every eligible observation is below it and the largest retains at least 2x headroom (at most 125 ms).
Otherwise the platform stays correctness-only. A new ceiling must not be invented from one outlier or one shared-runner sample.

The `relay-clean-v1` cohort decides issue #274's lane placement:

- **macOS stays correctness-only**, permanently. Its dedicated-process distribution contains observations above the 125 ms headroom ceiling (worst p99 ≈ 165 ms) while every
  correctness oracle stayed green — direct evidence that hosted-macOS wall clock tracks shared-tenancy scheduling, not relay behavior.
- **Linux and Windows keep their existing 250 ms p99 wall-clock ceiling** in the broad Nextest matrix, unchanged (the gate excludes only macOS). The cohort validates keeping it:
  worst dedicated-process observations were ≈ 12 ms (Linux) and ≈ 24 ms (Windows) with zero backpressure, at least 5x inside the 125 ms candidacy bar.
- **No new dedicated isolated PR timing job is added for any platform**: no platform needs more gating than it already has, correctness oracles run everywhere, and issue #379's
  path-aware per-PR fan-out proposal was replayed against merge history and closed as not planned (2026-09-12).

Issue #274's comment history retains the full per-allocation audit (manifests, toolchain/workload pins, and the per-OS distributions, including the final cohort allocation).

P56's H14 validation uses the existing `scenario-profiles` job in `Verification Nightly`, preserving the same profile-CI runner and precursor context as the post-fix baseline. The
exact `unsupported_message_pack_fallback_does_not_flap_weaker_recipient` selector runs after unrelated scenario or relay-matrix failures when checkout, the Rust toolchain, and
Nextest setup succeeded. Its raw log and versioned attempt manifest are uploaded immediately afterward for the repository's 30-day maximum, before a later experiment can fail or
consume the job timeout. That retention covers the 20-allocation cohort plus a 10-day margin only at the nominal daily cadence; maintainers audit incrementally and download
attempts before expiry if schedule gaps stretch collection beyond 30 days.

The fixed cohort is `h14-capacity-v1`: the first 20 consecutive scheduled, first-attempt allocations after the P56 production fix. Eligibility depends only on the scheduled event
and first run attempt, never on test outcome, artifact presence, or completeness. A RED, cancelled, skipped, missing, or incomplete attempt therefore breaks acceptance instead of
creating a sliding green-only window; reruns and manual/PR runs are diagnostic. Scheduled run `31070254464` was manually audited before manifests existed and remains the first
eligible observation because this evidence-only instrumentation changes neither production code, workload, runner context, nor test oracle. A cohort restart requires a documented
causal fix or workload change and a new contract version.

## Code Coverage

```bash

cargo install cargo-tarpaulin
cargo tarpaulin --out Html --output-dir coverage

```

Open `coverage/index.html` to view results.

## Docker Development

### Build Image

```bash

docker build -t signal-fish-server .

```

### Build with Cache

```bash

docker build -t signal-fish-server --cache-from ghcr.io/ambiguous-interactive/signal-fish-server:latest .

```

### Run Image

The image ships the secure compiled defaults (metrics auth and the app-ID allowlist on). For a local trial, opt into the open development posture explicitly:

```bash

docker run --rm -p 3536:3536 \
  -e SIGNAL_FISH__SECURITY__ENFORCE_APP_ID_ALLOWLIST=false \
  -e SIGNAL_FISH__SECURITY__REQUIRE_METRICS_AUTH=false \
  signal-fish-server

```

### With Custom Config

```bash

docker run -p 3536:3536 -v ./config.json:/app/config.json:ro signal-fish-server

```

## Project Structure

```text

signal-fish-server/
├── src/
│   ├── main.rs                  # Binary entry point
│   ├── lib.rs                   # Library crate root
│   ├── server.rs                # EnhancedGameServer core
│   ├── auth/                    # Public app-ID allowlist
│   ├── config/                  # Configuration
│   ├── coordination/            # Room coordination
│   ├── database/                # Database trait + impl
│   ├── protocol/                # Message types
│   ├── security/                # TLS and crypto
│   ├── server/                  # Room service logic
│   └── websocket/               # WebSocket handlers
├── tests/                       # Integration tests
├── benches/                     # Benchmarks
├── config.example.json          # Example config
├── Cargo.toml
└── Dockerfile

```

## Adding a New Feature

1. **Write tests first**

   ```bash
   # Add test in tests/integration_tests.rs
   cargo test test_new_feature -- --nocapture
   ```

2. **Implement the feature**

   ```bash
   # Make changes in src/
   cargo build
   ```

3. **Run full test suite**

   ```bash
   cargo test --all-features
   ```

4. **Lint and format**

   ```bash
   cargo fmt
   cargo clippy --all-targets --all-features -- -D warnings
   ```

5. **Update documentation**

   - Add doc comments to public APIs
   - Update CHANGELOG.md
   - Update README.md if user-facing

## Debug Logging

Set log level:

```bash
RUST_LOG=debug cargo run

```

Trace level (very verbose):

```bash

RUST_LOG=trace cargo run

```

Module-specific logging:

```bash

RUST_LOG=signal_fish_server::websocket=debug cargo run

```

## Profiling

### CPU Profiling

Profile the `profiling` Cargo build. It is the release build with symbols and
line tables (`[profile.profiling]` in `Cargo.toml`). The release build strips
symbols, so a profile of it does not resolve. Record results for issue #1921
in [the JSON and I/O evaluation](development/json-io-evaluation.md).

1. Build the capacity runner first if you need it, then build the server
   last. The server binary is `target/profiling/signal-fish-server`. The
   first command saves the runner's path in `RUNNER` for step 3, so run both
   steps in one shell.

   ```bash
   RUNNER="$(cargo test --locked --profile profiling --features tls \
     --test capacity_runner --no-run --message-format=json |
     jq -r 'select(.target.name == "capacity_runner") | .executable // empty')"
   cargo build --locked --profile profiling --features tls
   ```

   The runner's `CARGO_BIN_EXE_signal-fish-server` is the same path. The test
   build writes a server binary there that has the test-only tokio features
   (`process` and `test-util`). The last `cargo build` puts the release-feature
   binary back. Start that binary yourself, as in step 3.

2. Probe the hardware events. If this command fails, add `-e cpu-clock` to
   `perf record` in step 3.

   ```bash
   perf stat -e cycles -- true
   ```

3. Start the server, sample it during a runner cell, and fold the stacks. This
   configuration turns off app-ID and metrics authentication so the runner
   can connect and read metrics. The server listens on all interfaces. Use it
   only where other machines cannot reach port 3536: on an isolated host, or
   with the port blocked by the host firewall.

   ```json
   {
     "port": 3536,
     "server": { "enable_reconnection": true, "reconnection_window": 300 },
     "security": {
       "enforce_app_id_allowlist": false,
       "require_metrics_auth": false,
       "cors_origins": "*",
       "max_connections": 100000,
       "max_connections_per_ip": 100000
     },
     "protocol": { "sdk_compatibility": { "enforce": false } },
     "logging": { "enable_file_logging": false },
     "session": { "default_topology": "relay" },
     "rate_limit": { "max_room_creations": 1000000 }
   }
   ```

   Save it as `profile-config.json`. Start the server with the production log
   settings (`RUST_LOG=info`, no `RUST_BACKTRACE`). The dev container sets
   `RUST_LOG=debug` and `RUST_BACKTRACE=1`, and a backtrace capture for each
   error can add CPU time. Set `SERVER_CPUS` and `RUNNER_CPUS` to disjoint
   sets of the CPU IDs that `taskset -pc $$` lists as allowed. The example
   values need CPUs 0-11. The example cell is 4 rooms x 4 players at 250 sends
   per sender per second. Read `utime` and `stime` (fields 14 and 15 of
   `/proc/$PID/stat`, in clock ticks) before and after the cell. Their
   difference is the CPU time of the cell. If the server does not start, the
   block skips the cell and stops the server.

   ```bash
   SERVER_CPUS=0-7
   RUNNER_CPUS=8-11
   wait_for_server() {
     local deadline=$((SECONDS + 30))
     while ((SECONDS < deadline)) && kill -0 "$1" 2>/dev/null; do
       if curl -sf --max-time 2 http://127.0.0.1:3536/v2/health >/dev/null; then
         sleep 1; kill -0 "$1" 2>/dev/null && return 0; break
       fi
       sleep 0.2
     done
     echo "server did not start; see server.log" >&2; return 1
   }
   run_cell() {
     CAPACITY_RUNNER_ENDPOINT=ws://127.0.0.1:3536 CAPACITY_RUNNER_ROOMS=4 \
       CAPACITY_RUNNER_PLAYERS=4 CAPACITY_RUNNER_RATE_PER_SENDER=250 \
       CAPACITY_RUNNER_DURATION_SECS=10 CAPACITY_RUNNER_WARMUP_SECS=1 \
       CAPACITY_RUNNER_PAYLOAD_BYTES=256 CAPACITY_RUNNER_OUTPUT_DIR="$(mktemp -d)" \
       taskset -c "$RUNNER_CPUS" "$RUNNER" --include-ignored --nocapture \
       a_standalone_env_configured_run_writes_artifacts_and_replays 2>&1 | tee runner.log
   }
   env -u RUST_BACKTRACE RUST_LOG=info SIGNAL_FISH_CONFIG_PATH=profile-config.json \
     taskset -c "$SERVER_CPUS" target/profiling/signal-fish-server > server.log 2>&1 &
   PID=$!
   if wait_for_server "$PID"; then
     perf record -F 999 --all-user --call-graph dwarf --user-callchains -p "$PID" \
       -o /tmp/server.perf.data &
     PERF=$!
     read -r ut0 st0 < <(awk '{print $14, $15}' "/proc/$PID/stat")
     run_cell
     read -r ut1 st1 < <(awk '{print $14, $15}' "/proc/$PID/stat")
     kill "$PERF"; wait "$PERF" || true
     echo "utime $((ut1 - ut0)) stime $((st1 - st0)) ticks at $(getconf CLK_TCK)/s"
     perf script -i /tmp/server.perf.data > server.perf.txt
     perf script --no-inline -i /tmp/server.perf.data > server.noinline.txt
     inferno-collapse-perf < server.perf.txt > server.folded
     inferno-flamegraph < server.folded > server.svg
     awk '/^[^[:space:]]/ {getline leaf; n++
         if (leaf ~ /^[[:space:]]+[0-9a-f]+ / && leaf !~ /\[unknown\]/) ok++}
       END {printf "named leaf share: %.4f of %d samples\n", ok / n, n}' server.perf.txt
     python3 scripts/perf_cpu_buckets.py server.noinline.txt \
       --utime "$((ut1 - ut0))" --stime "$((st1 - st0))"
     grep ' valid: ' runner.log
   fi
   kill "$PID" 2>/dev/null; wait "$PID"
   ```

   Write `perf.data` to a Linux file system. On WSL2, `perf record` fails with
   "Bad address" on the 9p mount of a Windows drive. When
   `/proc/sys/kernel/perf_event_paranoid` is 2, `perf` refuses call graphs
   without `--user-callchains`, and samples user space only, so kernel time
   comes from `stime`. `samply record -p "$PID"` also unwinds with DWARF, but
   it needs `perf_event_paranoid` 1 or lower.

   Install the C library debug symbols (Debian `libc6-dbg`) before
   `perf script`. Without them, about 8% of samples end in unnamed `libc`
   code. The `awk` command prints the share of samples whose first frame
   names a function. A sample with no frame counts as unnamed.
   `scripts/perf_cpu_buckets.py` prints the share of server CPU in each
   bucket of issue #1926. It reads each stack from the leaf toward the root.
   The first serde_json, tungstenite, tokio, socket I/O, or tracing frame
   owns the sample. If server code comes first, the innermost clock read,
   lock or atomic, allocation or copy, or syscall stub decides. A server
   `std::io::Write` impl does not stop the search, because serde_json encodes
   through it. Give the script `--no-inline` output: with inline expansion,
   `perf` prints some addresses only as inlined frames, which have no module
   path, so their code goes to the caller. The script warns when it sees
   inlined frames. To count every stack that holds a function, inlined or
   not, give `--stack-contains` the `server.perf.txt` output. The kernel
   bucket is the `stime` share. `--all-user` keeps kernel samples out where
   the host allows them; the script refuses kernel frames.
   The last command prints the runner's verdict. Use a profile only
   when that line ends in `valid: true`. After a whole-process pause the
   runner runs the cell again and adds a `retried` note to the line. Do not
   use such a profile: its samples and CPU time include the discarded first
   attempt.

4. Do not take CPU numbers from a build with `-C force-frame-pointers=yes`.
   Frame pointers change the generated code.

5. Record the environment with each profile: the instance type, `uname -r`,
   and `/sys/devices/system/clocksource/clocksource0/current_clocksource`. On
   a t4g instance, also record the CPU credit balance and the steal time.

6. For a syscall breakdown, run the cell again with the server under
   `strace`, in the same shell as step 3. `strace -p` needs
   `/proc/sys/kernel/yama/ptrace_scope` 0 or `CAP_SYS_PTRACE`, so `strace`
   starts the server. It writes the table when the server exits.

   ```bash
   env -u RUST_BACKTRACE RUST_LOG=info SIGNAL_FISH_CONFIG_PATH=profile-config.json \
     taskset -c "$SERVER_CPUS" strace -f -c -o server.strace.txt \
     target/profiling/signal-fish-server > server.log 2>&1 &
   STRACE=$!
   if wait_for_server "$STRACE"; then run_cell; fi
   pkill -TERM -P "$STRACE"; wait "$STRACE"
   head -n 20 server.strace.txt
   ```

   Use that run for syscall counts only. `strace` slows each syscall, and the
   cell can fail its own checks. Do not take CPU numbers from it.

Install the tools with the Debian `linux-perf` and `libc6-dbg` packages and
`cargo install samply inferno`.

### Memory Profiling

```bash

cargo install cargo-valgrind
cargo valgrind --bin signal-fish-server

```

## Common Development Tasks

### Add a Protocol Message

1. Add enum variant to `ClientMessage` or `ServerMessage` in `src/protocol/messages.rs`
2. Implement serialization/deserialization
3. Add handler in `src/server.rs` or `src/server/` submodule
4. Add tests in `tests/integration_tests.rs`
5. Update protocol documentation in `docs/protocol.md`

### Add a Configuration Option

1. Add field to appropriate config struct in `src/config/`
2. Add default value in `src/config/defaults.rs`
3. Add validation in `src/config/validation.rs`
4. Update `config.example.json`
5. Add tests for default, custom, and invalid values

### Add a New Endpoint

1. Add route in `src/websocket/routes.rs`
2. Implement handler function
3. Add tests in `tests/e2e_tests.rs`
4. Update endpoint documentation

## Testing Strategy

### Unit Tests

Place in the same file as the code:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_room_code_generation() {
        let code = generate_room_code(6);
        assert_eq!(code.len(), 6);
    }
}

```

### Integration Tests

Place in `tests/` directory:

```rust
#[tokio::test]
async fn test_create_and_join_room() {
    let server = create_test_server().await;
    // Test multi-step flows
}

```

### E2E Tests

Test full WebSocket flows:

```rust
#[tokio::test]
async fn test_websocket_connection() {
    let addr = spawn_test_server().await;
    let ws = connect_websocket(&addr).await;
    // Test complete session
}

```

## MSRV and Toolchain Management

### Minimum Supported Rust Version (MSRV)

The project MSRV is defined in `Cargo.toml` (`rust-version = "1.94.0"`). This is the oldest Rust compiler version guaranteed to build the project.

### Verifying MSRV Consistency

Before committing changes that update the MSRV, verify all configuration files are consistent:

```bash

./scripts/check-msrv-consistency.sh

```

This script validates that the following files all use the same Rust version:

- `Cargo.toml` (source of truth)
- `rust-toolchain.toml` (developer toolchain)
- `clippy.toml` (MSRV-aware lints)
- `Dockerfile` (production build environment)

### Updating MSRV

When a dependency requires a newer Rust version, follow the MSRV update checklist:

1. **Update all configuration files**:
   - `Cargo.toml`: `rust-version = "1.XX.0"`
   - `rust-toolchain.toml`: `channel = "1.XX.0"`
   - `clippy.toml`: `msrv = "1.XX.0"`
   - `Dockerfile`: `FROM rust:1.XX-bookworm`

2. **Verify consistency**:

   ```bash
   ./scripts/check-msrv-consistency.sh
   ```

3. **Test with new MSRV**:

   ```bash
   cargo clean
   cargo check --locked --all-targets
   cargo test --locked --all-features
   ```

4. **Update documentation**:
   - Update this file's Prerequisites section
   - Update `CHANGELOG.md`
   - Document reason for MSRV bump in commit message

See [MSRV Management](https://github.com/Ambiguous-Interactive/signal-fish-server/blob/main/.llm/skills/msrv-management/SKILL.md) for comprehensive MSRV management guidance.

## Continuous Integration

The project uses GitHub Actions for CI. All PRs must pass:

- `cargo fmt --check` - Code formatting
- `cargo clippy --all-targets --all-features -- -D warnings` - Rust linting
- `cargo test --all-features` - All tests
- `cargo build --release` - Release build
- **MSRV verification** - Validates MSRV consistency and builds with exact MSRV
- **Markdown linting** - Validates markdown files for formatting and best practices
- **Spell checking** - Checks for typos in code and documentation
- **YAML validation** - Validates workflow files and configuration
- **Actionlint** - Validates GitHub Actions workflow syntax

### Running All CI Checks Locally

Before pushing, run all CI checks locally:

```bash
# Format check
cargo fmt --check

# Clippy
cargo clippy --all-targets --all-features -- -D warnings

# Tests
cargo test --all-features

# Markdown linting
./scripts/check-markdown.sh

# Spell checking (install with: cargo install typos-cli)
typos

# MSRV consistency
./scripts/check-msrv-consistency.sh

# Fast hook-equivalent policy checks over unstaged work
pwsh -NoLogo -NoProfile -NonInteractive -File scripts/hooks/pre-commit.ps1 -Worktree
pwsh -NoLogo -NoProfile -NonInteractive -File scripts/hooks/pre-push.ps1 -Worktree

# Canonical local preflight, including hook readiness, LLM policy checks, markdown,
# workflow hygiene, docs/changelog consistency, and policy test suites.
./scripts/run-local-ci.sh

```

Enable git hooks as a final last-resort guard:

```bash

./scripts/enable-hooks.sh

```

## Release Process

Use the two reviewed workflows in the [release runbook](releasing.md):

1. Dispatch **Prepare Release**, review its generated version/changelog pull request, and merge only after required checks pass.
2. Dispatch **Release - Publish Crate** from the default branch. It selects the reviewed version-introduction commit and creates the immutable annotated tag, crate, GitHub Release,
   binaries, SBOM, and versioned container artifacts.
3. Run the independent public-artifact verification from the release runbook.

Do not edit release metadata or create and push version tags by hand during the normal release path.

## Next Steps

- [Library Usage](library-usage.md) - Embedding the server
- [Architecture](architecture.md) - System design
