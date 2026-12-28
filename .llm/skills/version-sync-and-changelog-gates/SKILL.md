---
name: version-sync-and-changelog-gates
description: >-
  Apply project guidance for version sync and changelog gates. Use when changing public
  behavior, docs/examples, or release-related files.
---

# Version Sync and Changelog Gates

---

## Rules

1. `Cargo.toml` `[package].version` is canonical for project version references.
2. Selected version references in docs/LLM context must match that version.
3. `CHANGELOG.md` must remain Keep a Changelog compliant.
4. Non-internal changes need `CHANGELOG.md`, unless an explicit internal-refactor
   declaration binds the exact before/after blobs and records why users see no change.
5. `[Unreleased]` entries describe user-visible change only (issue #722).
   `Tests:`/`CI:` bullets (including markup-wrapped or indented variants)
   are rejected by the checker and the pre-commit hook.
6. Rust diffs confined to a file's trailing test module are internal work:
   the changelog gate exempts them, so a test-only session needs no entry.
   The convention is that `#[cfg(test)] mod tests { ... }` is the final item
   of a source file. The new side must always satisfy it; when the base
   side has a test module it must satisfy it too and deletions are keyed on
   the old marker, while a base without any test module refuses every
   non-blank deletion. Production code above the test module, or after it
   on either side, keeps the file in scope.
7. `[Unreleased]` entries stay on one physical line (issue #2059). The checker
   and pre-commit hook reject wrapped or indented continuation lines; shorten
   the entry instead of wrapping it. Released history is cleaned in batches.

## Release History Invariants

Changelog validity is file-backed and must be identical in a tagless/shallow
checkout and a full clone. Never use a fetched Git tag as a substitute for a
missing dated release section.

- Keep exactly one `[Unreleased]` section first.
- Keep unique, strictly descending `X.Y.Z` release headings with real dates.
- Point `[Unreleased]` from the newest dated release to `HEAD`.
- Link every release to the immediately adjacent older section; only the oldest
  release uses a direct tag link.
- Before a normal version bump, require `Cargo.toml` to equal the newest dated
  release and require its annotated `vX.Y.Z` tag to resolve to an ancestor of
  `HEAD`. Reject an existing target section or local target tag before mutation.

An explicit `--bump refresh` can update an unpublished prepared version after
remote-tag and registry absence checks. See [the release runbook](../../../docs/releasing.md).
Normal version bumps still require the released baseline. The script's
preflight and postflight checks are intentional atomicity boundaries; do not
weaken them by widening CI checkout depth or by making correctness conditional
on repository topology.

## Version Scan Scope

`scripts/check-doc-consistency.sh` scans first-party Markdown for
`signal-fish-server = "<version>"` dependency examples, including `.llm` guidance.
It intentionally prunes generated, vendored, and fixture directories such as
`target/`, `third_party/`, `node_modules/`, `site/`, `.git/`, `test-fixtures/`,
and `mutants.out/` at any depth so copied upstream docs or generated output do
not false-fail against this crate's `Cargo.toml`.

Versionless dependency examples using `path`, `git`, `workspace`, or `registry`
without a `version = "..."` key are rejected. They cannot be auto-synced on a
version bump and would make the hook and CI disagree. In prose, describe local
path dependencies without writing a TOML assignment; in templates, use the
`<version>` placeholder.

---

## Commands

```bash
# Full policy validation
./scripts/check-doc-consistency.sh

# Pre-commit scope validation (staged files)
./scripts/check-doc-consistency.sh --staged

# PR scope validation (hosted CI passes the same pair it diffs for names)
./scripts/check-doc-consistency.sh --diff-base "BASE...HEAD" --changed-files src/main.rs
```

The `--diff-base` revision pair is what lets the changelog gate classify
test-module-only Rust diffs as internal in changed-files mode; without it,
changed-file mode conservatively treats every non-internal Rust file as
production.

---

## Non-Internal Change Gate

The following paths are classified as internal (no CHANGELOG entry required):

- **Dot-directories:** `.github/`, `.githooks/`, `.devcontainer/`, `.config/`, `.vscode/`, `.claude/`, `.llm/`
- **Dev/build directories:** `scripts/`, `tests/`, `test-fixtures/`, `target/`, `progress/`, `tools/repo-checks/`
- **Extracted Rust tests:** `*_tests.rs`, `*_test.rs`, and nested `tests.rs`
  under `src/` or `clients/native/src/`; these files contain test code only.
- **Fixture lockfiles:** `Cargo.lock` in `fuzz`, `clients/native`, `clients/fortress`,
  `clients/fortress-wasm`, `third_party/rtc-sctp`, `third_party/rtc`, and `third_party/webrtc`.
- **Standalone files:** `Cargo.lock`, root tooling `package.json`/`package-lock.json`,
  `PLAN.md`, `AGENTS.md`, `pre-push.txt`, `logs_*.zip`
- **Lint/tool configs:** `.rumdl.toml`, `.rumdl-version`, legacy `.markdownlint*`,
  `.lychee.toml`, `.lycheecache`, `.typos.toml`, `.yamllint.yml`
- **VCS/Docker ignores:** `.gitignore`, `.dockerignore`
- **Build tool configs:** `clippy.toml`, `deny.toml`, `tarpaulin.toml`, `rust-toolchain.toml`, `mkdocs.yml`, `requirements-docs.txt`

Any changed file outside internal-only scope requires a `CHANGELOG.md` update,
unless its exact diff has an internal-refactor declaration. See
[development instructions](../../../docs/development.md#internal-refactors-without-release-notes).
The declaration must change with the source. Old declarations never exempt
later changes; changed content, stale base, malformed records, and undeclared
paths fail closed. Review the rationale as part of the normal PR review.

The pre-commit hook mirrors this gate: `Test-ChangelogGate` in
`scripts/hooks/pre-commit.ps1` fails a commit whose non-internal staged files
lack a staged `CHANGELOG.md` change, so the failure surfaces at commit time
instead of one hosted-CI round-trip later.

When adding a new internal path category, update all of:

- `is_internal_path()` in `scripts/check-doc-consistency.sh`
- `$script:ChangelogInternalPathGlobs` in `scripts/hooks/pre-commit.ps1`
- The test fixture at `.github/test-fixtures/test-doc-consistency.sh`
- The dependency-only classification in `.github/workflows/ci.yml`

`tests/doc_consistency_policy_tests.rs` locks the hook/checker lists in
lockstep.

---

## Related Skills

- [Classify User Visible Changes](../classify-user-visible-changes/SKILL.md)
- [Update Changelog Keep A Changelog](../update-changelog-keep-a-changelog/SKILL.md)
- [Review Changelog Entries](../review-changelog-entries/SKILL.md)
- [Doc Accuracy Guarantees](../documentation/references/accuracy-and-drift.md)
