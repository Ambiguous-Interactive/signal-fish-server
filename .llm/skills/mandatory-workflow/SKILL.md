---
name: mandatory-workflow
description: >-
  Run the repository's required formatting, linting, testing, and validation sequence. Use before
  completing or committing any change and when reproducing local CI gates.
---

# Mandatory Workflow

---

## When to Use

- After making ANY code change (Rust)
- Before committing or creating a PR
- When CI fails on lint/format/validation checks
- Setting up a new development environment

---

## When NOT to Use

- Choosing test strategies (see [Testing Core Patterns](../testing/SKILL.md))
- Configuring clippy rules (see [Clippy And Linting](../clippy-and-linting/SKILL.md))

---

## TL;DR

1. **Read the code** before modifying it — NEVER modify code you haven't read.
2. **Run the appropriate linters** after every change (see table below).
3. **Zero warnings, zero errors, zero production panic macros** — all linters and policy checks enforce strict compliance.
4. **For user-visible changes**: run changelog flow
   [Classify User Visible Changes](../classify-user-visible-changes/SKILL.md) ->
   [Update Changelog Keep A Changelog](../update-changelog-keep-a-changelog/SKILL.md) ->
   [Review Changelog Entries](../review-changelog-entries/SKILL.md).

---

## Core Workflow (Every Change)

Use the local and hosted split below as the authoritative command policy.
Do not run full tests, docs, or dependency scans before every push. Explicit
`--deep` runs reproduce hosted checks when investigation requires them.

### Local vs hosted-CI work split (Required)

Expensive verification belongs to hosted CI, not the local agent loop:

- **Run locally**: `cargo fmt`, plus narrowly targeted red-green checks for
  the changed seams, scoped to the owning test target so the edit-test loop
  stays fast (measured: a bare `-E 'test(<name>)'` filterset still rebuilds
  every test binary, ~20 s; a target-scoped run rebuilds one, ~6 s):
  `cargo nextest run --test <target> -E 'test(<name>)'` — use `--lib` for
  unit tests under `src/`. Avoid unscoped `cargo nextest list`, which builds
  every target. While iterating, scope clippy the same way:
  `cargo clippy --test <target> --all-features`.
  `scripts/dev-loop.sh <test-name> [...]` (options: `--all-features`,
  `--clippy`, `--dry-run`) does the resolution and runs the scoped command,
  so the fast path is one command.
- **Run once before publication, not every loop**: the full local gate
  `cargo fmt` + `cargo clippy --all-targets --all-features` (zero warnings).
- **Do NOT run locally**: full `cargo test`/nextest sweeps, `cargo doc`,
  `cargo deny`, mutation testing, or whole integration binaries. Open the PR
  and let hosted CI run them; a red hosted check is the RCA signal, and any
  local replication must be the narrowest reproduction that shows it.

### Root-cause closure (Required)

Fix the failure class, not only the reproduction.

- State the invariant or failure class, then search every sibling path that
  shares it. Fix in-scope siblings in the same change and file linked issues for
  out-of-scope instances.
- Prefer structural prevention: an exhaustive type or match, one shared
  validator or commit choke point, a source-policy test, a ratchet, or a
  model/property check.
- A regression test alone proves one example. Add a structural guard when
  recurrence is plausible.
- If the root cannot close in this change, file or update a tracking issue with
  concrete acceptance criteria and link it with `Refs #N`. Do not hide the root
  in a comment.
- A green default PR lane does not cover an opt-in feature mode, embedded
  runtime drop, or scheduled-only platform/sanitizer job. Run the matching
  bounded control or link a tracking issue.
- Check recurring classes: accepted-but-unused config values; hand-copied state
  snapshots or fuzz mirrors; player-state mutation without source lifecycle
  fencing; validation or liveness refresh outside a post-validation choke point;
  duplicated error text across code, docs, and emission sites; binary depth or
  trailing-byte checks at only one call site; request paths without one terminal
  reply; scripts that accept malformed or empty tool output; duplicate effective
  cap or snapshot roster logic; integrity checks fed by unverified client echoes;
  custom parsers without fuzz or differential coverage; and long-lived tasks that
  leak when an embedded runtime drops.

### Affected configuration validation

```bash
# Run when the owning configuration changes
scripts/check-ci-config.sh           # Catch CI configuration issues
scripts/check-msrv-consistency.sh    # Verify MSRV consistency (if MSRV-related changes)
scripts/check-doc-consistency.sh     # Version sync + changelog + docs accuracy guard

```

- `check-ci-config.sh`: Catches outdated action versions incompatible with current `Cargo.lock`

  format (see [Supply Chain Audit Policy](../supply-chain-security/SKILL.md))

- `check-msrv-consistency.sh`: Validates all configuration files use the same Rust version as

  `Cargo.toml` (see [MSRV Management](../msrv-management/SKILL.md))

- `check-doc-consistency.sh`: Enforces Cargo version reference sync, Keep a Changelog

  structure/link validity, and protocol/documentation anti-drift checks (see
  [Doc Accuracy Guarantees](../documentation/references/accuracy-and-drift.md))

---

## Linting Requirements by File Type

| File Type        | Linter Commands                                          | Zero Tolerance |
| ---------------- | -------------------------------------------------------- | -------------- |
| **Rust** (`.rs`) | `cargo fmt && cargo clippy --all-targets --all-features` | No warnings    |

---

## Installing Linters (if missing)

```bash
# Rust toolchain
rustup component add rustfmt
rustup component add clippy

```

---

## Commit and Pull Request Policy

Do not create commits, push branches, or open pull requests unless the user has
explicitly requested publication (for example, "open a PR" or "advance this to a
green PR"). When publication is explicitly requested, the agent may perform the
complete workflow after confirming the intended diff:

1. Stage only files that belong to the requested change; preserve unrelated user
   changes.
2. Create a terse, intentional commit.
3. Push the current topic branch with local `git`.
4. Create and inspect the pull request with the connected VS Code GitHub
   extension / GitHub app.
5. Monitor required checks and continue fixing in-scope failures until the PR is
   green.
6. For GOAL.md sessions, follow the completion gate below.

GitHub CLI (`gh`) is an optional fallback, not a prerequisite. Its absence is not
a blocker when the Git remote accepts pushes and the connected VS Code GitHub
extension / GitHub app can perform the operation. Use an authenticated `gh` only
when the extension/app cannot perform a required operation.

Write commit messages and PR text in Simplified Technical English, extremely
short (see `.llm/context.md`, "Writing Style for User-Facing Text").

Suggested commit message format:

```text

<type>: <imperative subject>

feat: add spectator mode to rooms
fix: resolve WebSocket cleanup race (#152)
perf: reduce allocations in message broadcast
test: add concurrency tests for room joins
docs: update protocol documentation
chore: update MSRV from 1.87.0 to 1.88.0

```

**When changes are ready and publication was not explicitly requested:**

1. ✅ Verify all checks pass (fmt, clippy, test)
2. ✅ Provide commit instructions to user
3. ❌ Do not infer permission to commit or publish

---

## GOAL completion gate

A GOAL.md session ends only after its fully green PR is merged and local git
state matches the remote base. The goal authorizes this merge; do not ask for
approval again. This rule takes precedence over older user-commit-only advice
in other skills for this authorized workflow.

1. Refresh the PR and verify its current head SHA. Inspect all check runs,
   commit statuses, and triggered workflows, including paginated results.
   All applicable CI must pass; nothing may remain pending or failed.
   Accept policy skips only when the check does not apply to the change.
2. Inspect reviews, inline threads, and conversation comments. Address all PR
   feedback, resolve addressed threads, and satisfy repository merge rules.
   If fixes change the head, repeat CI and feedback verification.
   For API, protocol, or observable behavior changes, also verify the
   [external-client assessment](../../context-protocol-and-scenarios.md#active-external-clients):
   the PR links tracking issues in affected Rust, .NET, and Godot client repos
   and gives a reason for each unaffected client. Unknown impact requires an
   assessment issue. Client issue completion is separate from server CI.
3. Merge through the connected GitHub extension/app with the verified head SHA
   as the expected head. Verify GitHub reports the PR merged. A queued or
   auto-merge request alone does not prove completion.
4. Use local git to fetch and prune, switch to the PR base branch, and
   fast-forward it to its remote tracking branch. Verify local HEAD equals
   the freshly fetched remote base and the tracked worktree is clean.
   Preserve unrelated user work; do not force-reset or discard it.
5. Update the ignored plan and progress note with merge and sync evidence.
   Mark the goal complete and end the session. Do not start another task or
   PR after this gate passes.

If CI, feedback, merging, or local synchronization remains incomplete, keep
working on this PR within the session time limit. Record pending work at the
limit and keep the goal active. A green but unmerged PR is incomplete.

---

## Session-End Verification (MANDATORY)

Before ending a session, run the focused local checks and the one full local
lint gate described above. Use hosted CI for the expensive suites. A red
hosted check needs focused reproduction and a fix; a pending hosted check can
carry into the next session with its exact PR head and check state recorded in
`progress/`.

Limit each session to two hours of active work. Select the most user-impacting
achievable work and keep it in one PR. Stop starting new work at 90 minutes;
reserve the last 30 minutes for validation, delivery, and the progress note.
If CI or review remains pending at two hours, record the exact state and resume
that PR next session. Keep `PLAN.md` local and gitignored.

```bash
# Local gate for Rust changes
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
# Plus scoped tests for changed behavior and checks for changed file types.
```

If hook files or hook-adjacent policy code changed, run their focused policy
tests and profile pre-commit; keep the hook sub-second:

```bash
SIGNAL_FISH_HOOK_PROFILE=1 pwsh -NoLogo -NoProfile -NonInteractive -File scripts/hooks/pre-commit.ps1 -Worktree
```

Any run above 1000ms must be investigated before handoff.

---

## PR Checklist

- [ ] PR description includes the required before/after table and runtime and allocated-bytes table
- [ ] `cargo fmt` — no formatting issues
- [ ] `cargo clippy --all-targets --all-features` — zero warnings
- [ ] Scoped tests pass locally; required hosted tests pass on the current head
- [ ] Affected hosted documentation checks pass
- [ ] Applicable hosted dependency checks complete
- [ ] `scripts/check-ci-config.sh` — CI config validated
- [ ] `scripts/check-msrv-consistency.sh` — MSRV consistency verified (if MSRV changed)
- [ ] `scripts/check-doc-consistency.sh` — version/changelog/docs consistency validated
- [ ] New code has exhaustive tests (see [Testing Core Patterns](../testing/SKILL.md))
- [ ] Documentation updated (see [Documentation Standards](../documentation/SKILL.md))
- [ ] CHANGELOG decision documented via [Classify User Visible Changes](../classify-user-visible-changes/SKILL.md)
- [ ] CHANGELOG updated for user-facing changes via [Update Changelog Keep A Changelog](../update-changelog-keep-a-changelog/SKILL.md)
- [ ] CHANGELOG reviewed via [Review Changelog Entries](../review-changelog-entries/SKILL.md)
- [ ] Breaking changes documented
- [ ] MSRV update documented (if applicable, see [MSRV Management](../msrv-management/SKILL.md))

---

## Security Checklist (Pre-Merge)

- [ ] No `.unwrap()` on user input (see [Defensive Programming](../defensive-programming/SKILL.md))
- [ ] Production `.expect()` / `.unwrap()` additions have both a nearby `// SAFETY:` rationale
      and a matching `#[allow(clippy::expect_used)]` / `#[allow(clippy::unwrap_used)]`
- [ ] Rate limiting in place for public endpoints
- [ ] Auth tokens validated before privileged operations
- [ ] No secrets logged (check tracing fields)
- [ ] Input length limits enforced
- [ ] No integer overflow in arithmetic (use `saturating_*` or `checked_*`)
- [ ] No unchecked array/slice indexing (use `.get()` or `.last()`)

Use [Web Service Security Auth](../web-service-security/SKILL.md)
and [Code Review Checklist](../code-review-checklist/SKILL.md) skills for comprehensive audit.
