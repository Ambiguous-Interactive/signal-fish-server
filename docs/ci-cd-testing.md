# CI/CD Testing and Preventative Measures

This document describes the comprehensive testing and automation infrastructure designed to prevent CI/CD issues from recurring.

## Table of Contents

- [Overview](#overview)
- [Test Infrastructure](#test-infrastructure)
- [Pre-commit Hooks](#pre-commit-hooks)
- [Helper Scripts](#helper-scripts)
- [Running Tests Locally](#running-tests-locally)
- [Troubleshooting](#troubleshooting)
- [Architecture Decisions](#architecture-decisions)

## Overview

The CI/CD testing infrastructure was created in response to several actual production issues:

1. **Link check failures**: Placeholder URLs (e.g., `https://github.com/owner/repo`) causing lychee to fail
2. **Markdown lint failures**: Missing language identifiers on code blocks (MD040 rule)
3. **MSRV inconsistencies**: Mismatched Rust versions between Cargo.toml, Dockerfile, and CI workflows
4. **AWK compatibility**: Non-portable AWK patterns causing failures with different AWK implementations

### Goals

- **Prevent entire categories of issues**, not just specific bugs
- **Fast feedback loops** with pre-commit hooks and helper scripts
- **Data-driven tests** that are easy to extend with new test cases
- **Clear diagnostics** with actionable error messages
- **Documentation** for troubleshooting and maintenance

## Test Infrastructure

All CI/CD tests are located in [`tests/ci_config_tests.rs`](../tests/ci_config_tests.rs).

### Test Categories

#### 1. Link Check Tests

Tests that validate link checking configuration and catch broken links:

| Test | Purpose | What It Catches |
|------|---------|-----------------|
| `test_lychee_config_exists_and_is_valid` | Validates `.lychee.toml` exists and has required fields | Missing or malformed link checker config |
| `test_lychee_excludes_placeholder_urls` | Ensures placeholder URLs are excluded | Link checker failures on example URLs |
| `test_no_actual_placeholder_urls_in_docs` | Flags placeholder URLs that should be replaced | Documentation quality issues |
| `test_link_check_workflow_uses_lychee_config` | Verifies CI workflow references `.lychee.toml` | Config drift between local and CI |
| `test_lychee_config_format_is_valid_toml` | Validates TOML syntax | Syntax errors causing workflow failures |

**Example:** Preventing the placeholder URL issue

```rust
// This test ensures placeholders are excluded
let test_cases = vec![
    ("http://localhost", "Localhost URLs are placeholders"),
    ("https://github.com/owner/repo", "Generic placeholder pattern"),
    ("https://github.com/{}", "Template placeholder pattern"),
];
```

#### 2. Markdown Lint Tests

Tests that validate markdown formatting and consistency:

| Test | Purpose | What It Catches |
|------|---------|-----------------|
| `test_markdown_files_have_language_identifiers` | Ensures code blocks have language identifiers | MD040 violations (missing language on code blocks) |
| `test_markdown_no_capitalized_filenames_in_links` | Catches capitalization issues in links | Link breakage on case-sensitive filesystems |
| `test_markdown_technical_terms_consistency` | Validates technical term capitalization (strips URLs/HTML before checking) | Inconsistent documentation (GitHub vs `github`) |
| `test_markdown_common_patterns_are_correct` | Data-driven pattern validation | Common formatting mistakes |
| `test_markdown_config_exists` | Validates `.rumdl.toml` exists | Missing markdownlint configuration |

**Example:** Data-driven pattern validation

```rust
let test_cases = vec![
    (
        r"```\s*$",
        "Code block without language identifier",
        "Add language: ```rust or ```bash",
    ),
    (
        r"\]\([A-Z]:/",
        "Windows path in link",
        "Use forward slashes in links",
    ),
];
```

#### 3. CI Workflow Validation Tests

Tests that validate CI workflow configuration:

| Test | Purpose | What It Catches |
|------|---------|-----------------|
| `test_link_check_workflow_exists_and_is_configured` | Validates link-check workflow setup | Missing or misconfigured link checking |
| `test_markdownlint_workflow_exists_and_is_configured` | Validates markdownlint workflow setup | Missing or misconfigured markdown linting |
| `test_doc_validation_workflow_has_shellcheck` | Ensures doc-validation validates its own scripts | AWK/bash syntax errors in workflows |
| `test_workflow_hygiene_requirements` | Data-driven validation of concurrency, timeouts, and permissions | Wasted CI resources, hanging jobs, overly permissive workflows |
| `test_ci_workflow_has_required_jobs` | Validates all required CI jobs exist (including the consolidated supply-chain job) | Accidental removal of safety-critical CI checks |

**Example:** Preventing AWK syntax errors

```rust
// This test ensures the doc-validation workflow validates its own inline scripts
assert!(
    content.contains("shellcheck"),
    "doc-validation.yml should include shellcheck validation of inline scripts.\n\
     This prevents shell/AWK syntax errors in workflow scripts."
);
```

#### Full CI verification on demand

Run the `CI` workflow from the Actions page with `Run workflow` and select `main`. A manual run checks Linux, macOS, and Windows lint and tests. It also runs the coverage gate, the
full MSRV suite, and the live dependency audit. The scheduled duplicate-head guard does not skip manual verification.

Pull requests keep the Linux-only cohort. The daily schedule keeps the macOS and Windows cohort, coverage, and the full MSRV suite. Manual documentation checks validate the current
tree with no historical change set.

#### Release Gating

The release workflow (`release.yml`) includes a `preflight` job that runs before `publish`. The preflight job uses the GitHub API (via the `gh` CLI) to verify that the required CI
workflows ("CI" and "Documentation Validation") passed on the commit being released. Each required workflow passes one of two legs: an exact successful default-branch `push` run at
that commit, or the merged release pull request's own `pull_request` run at the head that squash-produced the commit (identical content). If neither leg passes, the release is
blocked with actionable error messages. The preflight helper wrapper requires Python 3.10 or newer as `python3` or `python`.

Key design decisions:

- **Concurrency group with `cancel-in-progress: false`**: Unlike other workflows that cancel superseded runs, the release workflow never cancels in-progress runs because aborting a
  half-finished publish could leave crates.io in an inconsistent state.
- **`actions: read` permission**: The preflight job needs read access to workflow run statuses via the Actions API.
- **Required workflow names match `REQUIRED_WORKFLOW_NAMES`**: The preflight job checks the same workflows listed in the `REQUIRED_WORKFLOW_NAMES` constant in
  `tests/ci_config_tests.rs`, keeping the source of truth consistent.
- **Release the verified tag, without retargeting it**: `ensure-tag` creates or verifies the immutable annotated tag before publication. The GitHub Release step therefore supplies
  only that tag name. Supplying `target_commitish` is redundant for an existing tag and can make a historical retry require workflow-write permission when release workflows have
  since changed on the default branch; the workflow-scoped token cannot receive that permission. A validated existing Release is never modified during a retry. Before any asset
  replacement, the workflow fails closed unless the Release is public, has the expected name and notes, and records the exact source revision and image digest. SBOM/binary recovery
  then uses asset-only uploads with replacement enabled.

| Test | What It Validates |
|------|-------------------|
| `test_release_workflow_conventions` | Name, permissions, timeout, concurrency settings |
| `test_release_workflow_requires_preflight` | Preflight job exists, publish depends on it, required workflow names referenced |
| `test_release_identity_fails_closed_across_artifacts` | Immutable source identity is shared across artifacts without retargeting an existing release tag |

#### SBOM (Software Bill of Materials)

The CI workflow (`ci.yml`) generates a CycloneDX v1.5 JSON Software Bill of Materials on every push and pull request. Since the #512 supply-chain consolidation, the SBOM steps live
inside the `Dependency Audit` job (they share one runner setup with cargo-deny and cargo-audit) and stay skipped on the daily schedule, exactly like the standalone job they
absorbed. The SBOM captures dependency metadata (components, licenses, versions) in a machine-readable format for supply-chain auditing.

Key design decisions:

- **CycloneDX v1.5 JSON format**: Industry-standard SBOM format supported by dependency-track, Grype, and other security scanning tools.
- **90-day artifact retention**: Longer than the default 14-day coverage retention because SBOMs may be needed for post-release security audits.
- **`if: success()` on upload**: Ensures the SBOM artifact is only uploaded when generation succeeds, avoiding empty or invalid artifacts. Unlike coverage (which uses `if:
  always()` because partial reports are still useful for debugging), an SBOM from a failed generation has no value.
- **Non-blocking**: The SBOM steps do not gate other jobs. They generate useful metadata without slowing the pipeline.
- **Release attachment**: The release workflow (`release.yml`) also generates an SBOM and attaches it to the GitHub release as a downloadable asset (`sbom.cdx.json`).

| Test | What It Validates |
|------|-------------------|
| `test_sbom_job_generates_cyclonedx_json` | CycloneDX v1.5 JSON format and output filename |
| `test_sbom_job_uploads_artifact` | Artifact upload with 90-day retention |
| `test_sbom_job_upload_runs_on_success` | Upload step uses `if: success()` |
| `test_sbom_job_installs_cargo_sbom` | cargo-sbom installed via taiki-e/install-action |
| `test_sbom_job_has_reasonable_timeout` | Consolidated supply-chain ceiling stays generous |
| `test_release_workflow_generates_sbom` | Release workflow generates SBOM |
| `test_release_workflow_attaches_sbom_to_release` | SBOM attached to GitHub release |
| `test_release_sbom_has_continue_on_error` | Release SBOM step uses `continue-on-error: true` (regression guard) |

#### Audit (cargo-audit)

The CI workflow (`ci.yml`) runs `cargo audit` as a second-opinion vulnerability scanner alongside `cargo-deny`. Since the #512 supply-chain consolidation, the audit steps live
inside the `Dependency Audit` job, which keeps the stable `CI / Dependency Audit` check name. While cargo-deny provides broader policy checks (licenses, banned crates, source
verification), cargo-audit queries the RustSec advisory database directly and may catch advisories at different cadences.

Key design decisions:

- **Complements cargo-deny**: Two independent scanners reduce the chance of a missed advisory. cargo-deny and cargo-audit use the same RustSec database but different detection
  logic and update schedules.
- **Gating workflow job**: Unlike the staged safety jobs, cargo-audit is stable and reliable enough to fail its CI workflow via `continue-on-error: false`. Its steps are part of
  the repository-owned stable naming contract through the `Dependency Audit` job; external branch policy is configured separately.
- **Runs on schedule**: Like cargo-deny, the audit steps run on the daily cron schedule to catch newly published advisories.
- **Simple and focused**: The audit steps run only `cargo audit` with no extra flags, keeping the failure mode easy to diagnose.

**Test that enforces this:** `test_ci_workflow_has_required_jobs` (validates the Dependency Audit job exists in ci.yml)

#### Test Build and Nested Cache

The Linux test lane uses both `--profile ci` for nextest timeout settings and `--cargo-profile ci` for Cargo compilation. Cargo's existing CI profile removes debug data and keeps
the development profile's assertions and overflow checks. The full suite, non-TLS control, and H14 control use the same Cargo profile.

The lane keeps trybuild's dependency artifacts. Before cache save, an always-run Bash step creates `target/tests/target` under the effective target directory. The pinned cache
action walks that directory and `tests/trybuild`. Creating its missing sibling prevents the asynchronous missing-directory error while the cache action still removes workspace
artifacts. Other full-suite lanes retain their existing removal policy.

Six focused controls check the two build profiles, safe cache handling, and unset, empty, and space-containing target overrides. A fixture that executes the pinned cache cleaner
reproduces the old error and passes with preparation. Hosted cold and warm timings determine the performance result; a cache hit or a green rerun alone does not establish a CI time
improvement. See [#953](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/953).

#### Relay Allocation Ceilings

The CI workflow runs both production relay allocation harnesses on Linux for pull requests and manual verification. The harnesses check allocation operations, reallocations, and
allocated bytes for JSON, direct MessagePack, and mixed relay projections at room sizes 2, 8, and 16. The `Relay Allocation Ceilings` job waits on Quick Check, then runs both
unchanged optimized benchmarks beside Nextest. It has its own Rust dependency cache. The optimized build no longer delays Nextest, which uses a separate unoptimized build graph.

Both ceiling commands block the job on failure. External branch policy is configured separately. The daily dependency-audit schedule excludes this job. A cold run of the prior
combined job spent 224 seconds on the allocation builds and checks. This is a single baseline sample; hosted runs must measure the new job and the full pipeline before claiming a
CI speedup.

**Tests that enforce this:** `test_ci_enforces_relay_allocation_ceilings`, `test_ci_workflow_has_required_jobs`, and `test_ci_schedule_only_runs_security_jobs`.

#### Platform Cohorts (Lint / Nextest)

The `lint` and `nextest` jobs run a three-OS check-name inventory (`ubuntu-latest`, `windows-latest`, `macos-latest`) split into two cost cohorts (issues #513 and #512):

- **Per-event cohort (every push and pull request)**: the `ubuntu-latest` leg. Linux bills at 1x and matches the deployment platform.
- **Daily cron cohort (the noon UTC schedule)**: the `windows-latest` and `macos-latest` legs. Windows bills at 2x and macOS at 10x Linux per minute while the server deploys on
  Linux containers, so cross-OS lint/nextest signal runs daily against `main` instead of on every event — a Windows or macOS regression surfaces next-day instead of pre-merge. A
  tick whose head the same workflow already verified successfully skips the duplicate lanes (the fail-open verified-head guard, issue #702); a moved head or an expired freshness
  window always re-runs.

The cohort is a dynamic matrix: the cheap `ci-matrix` job (runs on every event, seconds of Linux time) emits `["ubuntu-latest"]` per push/PR and `["macos-latest","windows-latest"]`
on the schedule, and the lint/nextest matrices consume it via `os: ${{ fromJSON(needs.ci-matrix.outputs.os) }}`. A dynamic matrix is required because `matrix` is not an available
context in a job-level `if:` — a per-leg guard there is a workflow startup failure. The `CI / Lint (windows-latest)`, `CI / Nextest (windows-latest)`, `CI / Lint (macos-latest)`,
and `CI / Nextest (macos-latest)` check names keep existing (produced by the cron) and stay in the repository-owned stable naming contract. The `quick-check` fail-fast gate runs on
every event — including the schedule — because the cross-OS cron legs depend on its fail-closed result.

`Scheduled Run Report` runs each day. It keeps one open issue for each scheduled workflow that fails on `main`, and closes the issue when a scheduled run passes. It finds the
workflows by their `cron:` line.

**Tests that enforce this:** `test_ci_windows_and_macos_lanes_run_only_on_the_daily_cron`, `test_ci_schedule_only_runs_security_jobs`,
`test_ci_workflow_matrix_os_values_match_constant`, and `test_ci_quick_check_gate_guards_expensive_jobs`.

#### 4. Documentation Validation Alignment Tests

Tests that ensure the doc-validation workflow stays aligned with the naming contract and quality standards:

| Test | Purpose | What It Catches |
|------|---------|-----------------|
| `test_doc_validation_workflow_has_required_jobs` | Validates stable job keys and display names | Job renames that drift from repository policy |
| `test_doc_validation_path_filters_cover_critical_paths` | Ensures path filters include all doc-related files | Workflow skipping important file changes |
| `test_doc_validation_strict_rustdocflags` | Validates strict rustdoc flags are set | Silent documentation quality regression |
| `test_doc_validation_job_timeout_budgets` | Checks timeout-minutes are within budget | Hung jobs consuming CI minutes |

#### 5. MSRV Consistency Tests

Existing comprehensive tests for Rust version consistency (see previous documentation).

#### 6. CI Runtime and Flake Optimization Tests

Tests that validate CI runtime optimizations and flake prevention measures:

| Test | Purpose | What It Catches |
|------|---------|-----------------|
| `test_nextest_config_exists_and_is_valid` | Validates `.config/nextest.toml` exists with required settings | Missing or incomplete nextest configuration |
| `test_nextest_config_no_retries_by_default` | Ensures no blanket test retries (zero-flake policy) | Retries that mask real test failures |
| `test_ci_safety_shared_nightly_cache_prefix` | Validates Miri and ASan share nightly cache | Redundant nightly compilation across safety jobs |
| `test_msrv_job_verification_steps_are_cohort_disjoint` | Ensures MSRV check runs per event and its full suite runs on the daily cron only | Wasted CI minutes from duplicate suite executions |
| `test_docker_health_check_uses_exponential_backoff` | Validates exponential backoff in Docker smoke test | Fixed-interval retries wasting time |
| `test_release_sccache_failure_emits_warning` | Ensures sccache failures are visible | Silent build cache degradation |

#### 7. Skill Documentation Sync Tests

Tests that ensure LLM skill files stay in sync with tooling and policy:

| Test | Purpose | What It Catches |
|------|---------|-----------------|
| `test_dep_skill_contains_watch_list_section` | Validates dependency-management-cargo.md has watch list and ban policy sections | Accidental removal of dependency monitoring documentation |
| `test_dep_skill_contains_ban_policy_referencing_deny_toml` | Ensures ban policy references deny.toml and REQUIRED_DENY_BANS | Documentation drift from actual ban enforcement |
| `test_dep_skill_watch_list_references_real_crates` | Validates watch list contains real crate names with known risks | Empty or placeholder watch list entries |
| `test_audit_skill_contains_monitoring_obligations` | Validates supply-chain-audit-policy.md has monitoring, SLA, and escalation sections | Missing monitoring obligation documentation |
| `test_audit_skill_monitoring_references_tools` | Ensures monitoring section references cargo-deny, cargo-audit, and project scripts | Incomplete tool coverage in monitoring docs |

## Pre-commit Hooks

The pre-commit hook (`.githooks/pre-commit`) is a sub-second last-resort guard. It checks staged content only and delegates slow semantic validation to agent workflow,
`scripts/run-local-ci.sh`, and CI.

### What It Checks

For production Rust commits:

1. **Explicit panic-macro additions** in staged `src/**/*.rs` files, excluding test-only files and staged test-code ranges

For commits without production Rust files staged:

1. **Hook speed policy** for hook runner source files
2. **Generated skills index freshness** with deterministic index auto-repair
3. **Staged `.llm/*.md` file size policy**
4. **README badge style policy**

### Installation

```bash
# Enable pre-commit hooks
./scripts/enable-hooks.sh

# Verify installation
git config core.hooksPath
# Should output: .githooks
```

### Link Checking

Link checks stay out of git hooks. Run them through local CI or directly when working on docs:

```bash
# Check specific file deterministically (repository-owned links only)
lychee --config .lychee.toml --offline docs/setup.md

# Check all files deterministically
lychee --config .lychee.toml --offline '**/*.md'

# Optional network-dependent audit (never a required PR gate)
lychee --config .lychee.toml '**/*.md'
```

Required CI link checks run offline. A weekly, non-gating workflow audits external URLs for link rot without allowing an unowned host's latency or availability to make pull-request
validation flaky.

### Bypassing Hooks (Not Recommended)

```bash
# Only use in emergencies (e.g., fixing broken CI)
git commit --no-verify
```

## Helper Scripts

### 1. Fast Link Checking: `scripts/check-links-fast.sh`

Quickly validate links in modified files.

**Usage:**

```bash
# Check modified files (git status)
./scripts/check-links-fast.sh

# Check staged files only
./scripts/check-links-fast.sh --staged

# Check all markdown files
./scripts/check-links-fast.sh --all

# Check specific files
./scripts/check-links-fast.sh README.md docs/setup.md
```

**Features:**

- Fast offline mode by default (local links only)
- Respects `.lychee.toml` configuration
- Color-coded output
- Clear error messages

**Example output:**

```text
=========================================
Fast Link Check
=========================================

Checking modified markdown files...
Files to check: 3

Running lychee link checker...

✓ All local links are valid

Note: This was a fast check (--offline mode).
To check external links, run: lychee --config .lychee.toml <file>
```

### 2. Lychee Config Validation: `scripts/validate-lychee-config.sh`

Validate `.lychee.toml` configuration file. The wrapper requires Python 3.11
or newer as `python3` or `python`.

**Usage:**

```bash
./scripts/validate-lychee-config.sh
```

**What it checks:**

- Configuration file exists
- TOML syntax is valid
- Required fields are present
- Placeholder URL exclusions
- Common configuration mistakes
- Reasonable timeout and concurrency settings

**Example output:**

```text
=========================================
Lychee Configuration Validation
=========================================

[INFO]  Checking for .lychee.toml...
[OK]    .lychee.toml found
[INFO]  Testing configuration syntax...
[OK]    Configuration syntax is valid
[INFO]  Checking required fields...
[OK]    Found: max_concurrency
[OK]    Found: accept
[OK]    Found: exclude
[OK]    Found: timeout
[OK]    Found: user_agent
[INFO]  Checking placeholder URL exclusions...
[OK]    Excludes: http://localhost
[OK]    Excludes: http://127.0.0.1
[OK]    Excludes: ws://localhost
[OK]    Excludes: mailto:

=========================================
Validation Summary
=========================================
✓ All validations passed
```

### 3. Markdown Checking: `scripts/check-markdown.sh`

Validate and auto-fix markdown files.

**Usage:**

```bash
# Check all markdown files
./scripts/check-markdown.sh

# Auto-fix issues
./scripts/check-markdown.sh fix
```

### 4. Panic Policy Checking: `scripts/check-no-panics.sh`

Enforce zero-panic production code by detecting panic-prone patterns. Git hooks run only a staged explicit panic-macro guard for production Rust. This script is the slower full
panic-policy checker used by agent workflow, local CI, and CI.

**Usage:**

```bash
# Run all checks (clippy lints + pattern scanning)
./scripts/check-no-panics.sh

# Run only clippy panic-related lints
./scripts/check-no-panics.sh clippy

# Run only syntax-aware pattern scanning
./scripts/check-no-panics.sh patterns
```

**What it checks:**

- `panic!()`, `todo!()`, `unimplemented!()`, `unreachable!()`, and all `assert!` / `debug_assert!` macro families via a syn-based production-source scan
- `.unwrap()` and `.expect()` calls (via clippy lints)
- Unchecked array/slice indexing (`vec[i]`) via `clippy::indexing_slicing`
- Byte-indexed string slicing and unchecked arithmetic/deadline operations
- Both the server targets and standalone native-client targets, including the independently locked native Cargo graph
- Source-level aliases and lint suppressions that would bypass the policy

The scanner is a fail-closed syntactic baseline for first-party production code. Miri and sanitizer jobs provide complementary runtime coverage; the gate does not claim that
dependencies or allocation failure can never panic.

**CI integration:** The `lint` job's ubuntu leg in `ci.yml` runs this script on every pull request to `main`. Since the #558 job consolidation, the check is a step of that job
(sharing its runner, toolchain, and cache) instead of a standalone `CI / Panic Policy` job.

**Tests that enforce this:** `test_ci_lint_job_runs_panic_policy_check` (pins the script invocation and its ubuntu-only guard inside the lint job) and
`test_ci_workflow_has_required_jobs` (validates the lint job exists in ci.yml)

### 5. Outdated Dependency Checking: `scripts/check-outdated.sh`

Report outdated dependencies (compatible and incompatible updates). This is an informational tool — it always exits 0 and is not a CI gate.

**Usage:**

```bash
# Show all outdated dependencies
./scripts/check-outdated.sh

# Show only direct (root) dependencies
./scripts/check-outdated.sh --root-only

# JSON output
./scripts/check-outdated.sh --json
```

**Requires:** `cargo-outdated` (`cargo install cargo-outdated`)

**Test that enforces this:** `test_check_outdated_script_exists`

## Running Tests Locally

### Narrow Mutation Experiments

Use the scoped runner for name-filtered mutation experiments ([#1481](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1481)). Released cargo-mutants 27.1.0
ignores name filters for struct-field deletions. The runner uses upstream repair
[`b00aff0c`](https://github.com/sourcefrog/cargo-mutants/commit/b00aff0c6ca0670bccdf4eb2ece9e15c4c35c8b9).

```bash
# Install once into ignored progress/tools, then run the no-build selector checks.
python3 scripts/run-narrow-mutants.py --install
# Inspect the selected inventory before running a narrow experiment.
python3 scripts/run-narrow-mutants.py -- --list --re '^src/session_capability\.rs:'
# Run the same selection with the configured production oracle.
python3 scripts/run-narrow-mutants.py -- --re '^src/session_capability\.rs:'
```

Every invocation checks the installed source revision. It then checks struct-field inclusion, exclusion and nonmatching filters before forwarding any arguments. Use `--tool-root
PATH` for another isolated installation. The runner does not change `PATH`, the global tool, the CI tool pin, or the configured full oracle. The first install builds the pinned
source and needs network access.

Configuration file globs and command-line file globs combine. Use an anchored name filter to narrow the configured scope. If an experiment supplies its own test filter, report its
results only for that experiment. An unrelated mutant missed by a narrow test is not evidence about the full production oracle.

### Run All CI Config Tests

```bash
# Run all CI configuration tests
cargo test --manifest-path tools/repo-checks/Cargo.toml --test ci_config_tests

# Run with verbose output
cargo test --manifest-path tools/repo-checks/Cargo.toml --test ci_config_tests -- --nocapture

# Run specific test
cargo test --manifest-path tools/repo-checks/Cargo.toml --test ci_config_tests test_lychee_config_exists
```

### Run Pre-commit Checks Manually

```bash
# Run pre-commit hook manually (without committing)
.githooks/pre-commit

# Run individual checks
cargo fmt --check
./scripts/check-markdown.sh
./scripts/check-links-fast.sh --staged
```

### Python Tooling

`pyproject.toml` and `uv.lock` define one pinned Python environment for scripts,
Ruff, and mypy. Ruff owns formatting and lint. mypy checks every in-scope Python
source and uses strict checks for classified strict modules.

```bash
uv sync --frozen
uv run --frozen python scripts/check-python.py
# Apply Ruff formatting and safe lint fixes, then type-check.
uv run --frozen python scripts/check-python.py --fix
```

Every tracked `.py` file must have a strict `[[tool.mypy.overrides]]` entry or
an explicit rationale in `[tool.python-tooling.strict_exemptions]`. Every
directory outside `[tool.mypy].files` must have an explicit rationale in
`[tool.python-tooling.scope_exclusions]`. Add a strict override when a module
becomes strictly typed, and remove its exemption. The policy test in
`tests/ci_config_tests.rs` rejects any unclassified tracked Python file.

### Full CI Validation Locally

Python 3.11 or newer must be available as `python3` or `python` on `PATH` for
the repository script checks. uv 0.13.15 and `uv.lock` drive the Python tooling.

```bash
# Explicit deep diagnosis; routine iteration uses scripts/dev-loop.sh
python3 -c 'import tomllib'
uv run --frozen python scripts/check-python.py
cargo fmt --check
cargo clippy --all-targets --all-features
cargo test --all-features
cargo test --manifest-path tools/repo-checks/Cargo.toml

# Additionally run CI-specific checks
./scripts/check-ci-config.sh
./scripts/validate-lychee-config.sh
./scripts/check-markdown.sh
```

## Troubleshooting

### Common Issues and Solutions

#### 1. Link Check Failing on Placeholder URLs

**Symptom:**

```text
✗ https://github.com/owner/repo | 404 Not Found
```

**Solution:**

Add the URL pattern to `.lychee.toml` exclude list:

```toml
exclude = [
    "https://github.com/owner/repo/*",
    "https://github.com/{}/*",
]
```

**Why it happens:** Documentation uses placeholder URLs for examples.

**Test that prevents this:** `test_lychee_excludes_placeholder_urls`

#### 2. Markdown Lint Failing on Code Blocks

**Symptom:**

```text
README.md:42 MD040/fenced-code-language Fenced code blocks should have a language specified
```

**Solution:**

Add language identifier to code blocks:

`````markdown
<!-- Before (fails) -->
````text
code here
````

<!-- After (passes) -->
````bash
code here
````
`````

**Why it happens:** Missing language identifier prevents syntax highlighting.

**Test that prevents this:** `test_markdown_files_have_language_identifiers`

#### 3. MSRV Version Mismatch

**Symptom:**

```text
ERROR: Dockerfile Rust version must match Cargo.toml rust-version.
Expected: FROM rust:1.88.0 or FROM rust:1.88
Found: FROM rust:1.87
```

**Solution:**

Update Dockerfile to match Cargo.toml:

```dockerfile
FROM rust:1.88.0-bookworm AS builder
```

**Why it happens:** Manual updates to one file without updating others.

**Test that prevents this:** `test_msrv_consistency_across_config_files`

#### 4. AWK Pattern Not Working in CI

**Symptom:**

```text
awk: line 1: syntax error at or near /
```

**Solution:**

Use POSIX-compatible AWK patterns with an explicit Rust language-token boundary:

```bash
# Before (too strict and misses space-separated attributes)
awk '/^```rust$/ { ... }'

# After (POSIX compatible)
awk '/^```+[Rr]ust([[:space:],]|$)/ { ... }'
```

**Why it happens:** Different AWK implementations (gawk vs mawk), plus CommonMark fences can have attributes separated by commas or spaces. Bare prefixes such as `/^```[Rr]ust/`
are also unsafe because they match non-canonical languages like `rustic` and `rusty`.

**Test that prevents this:** `test_doc_validation_workflow_has_shellcheck`

#### 5. Pre-commit Hook Not Running

**Symptom:** Pre-commit checks don't run when committing.

**Solution:**

```bash
# Reinstall hooks
./scripts/enable-hooks.sh

# Verify configuration
git config core.hooksPath
# Should output: .githooks

# Check hook is executable
ls -la .githooks/pre-commit
# Should show: -rwxr-xr-x
```

**Why it happens:** Hooks not enabled or lost during git operations.

#### 6. Tests Failing After Config Changes

**Symptom:** CI tests fail after updating `.lychee.toml` or `.rumdl.toml`.

**Solution:**

```bash
# Run validation scripts
./scripts/validate-lychee-config.sh
./scripts/check-markdown.sh

# Run tests locally
cargo test --manifest-path tools/repo-checks/Cargo.toml --test ci_config_tests

# Check for syntax errors
# For .lychee.toml
lychee --config .lychee.toml --dump .lychee.toml

# For .rumdl.toml
bash scripts/check-markdown.sh
```

#### 7. Panic Policy Check Failing

**Symptom:**

```text
[no-panics] ERROR: Clippy detected panic-prone patterns
```

**Solution:**

Replace panic-prone patterns with safe alternatives:

```rust
// Before (fails panic policy)
let value = map.get("key").unwrap();
let item = vec[index];

// After (passes panic policy)
let value = map.get("key").ok_or(MyError::KeyNotFound)?;
let item = vec.get(index).ok_or(MyError::IndexOutOfBounds)?;
```

**What it checks:**

- `panic!()`, `todo!()`, `unimplemented!()`, `unreachable!()` macros
- `.unwrap()` and `.expect()` calls
- Unchecked array/slice indexing (`vec[i]`)

**Test that enforces this:** `test_ci_lint_job_runs_panic_policy_check` (validates the lint job runs the check)

**Local check:** `./scripts/check-no-panics.sh`

## Fuzz Supervision

The hosted fuzz job runs its shared build and every target through [`scripts/run-bounded-command.py`](../scripts/run-bounded-command.py). The helper starts the command in a new
process group, retains its complete log, and retires the whole group after the deadline.

GNU `timeout` signals the command's process group when it is not in foreground mode, but it can return as soon as the direct child exits, before `--kill-after` removes a
`SIGTERM`-ignoring descendant. A compiler descendant that inherits the step's stdout can then keep the step output pipe open after the wrapper returns. The step appears to run
until the job limit, and the retained job log may be missing. The helper signals the group, reaps the direct child, then waits for every remaining member before escalating to
`SIGKILL`.

The original PR #1607 attempt-1 job still has no recoverable internal log: GitHub returns BlobNotFound and the attempt archive is empty. Its source identity and timeout evidence
remain in [issue #1608](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1608). The helper and its focused controls cover the recoverable supervision boundary;
they do not claim the exact historical event. The same-head retry from attempt 2 passes all four targets with their unchanged budgets.

## Advanced Safety Workflow

The repository includes an advanced safety analysis workflow (`.github/workflows/ci-safety.yml`) that runs Miri and AddressSanitizer to detect undefined behavior and memory errors
that standard tests cannot catch.

### Failure and Branch-Protection Status

Miri and AddressSanitizer both propagate failures to the workflow. Neither job is currently a branch-protection required check, but a finding makes the Advanced Safety workflow
red. Both upload actionable diagnostic artifacts.

### Jobs

| Job | Tool | What It Detects | Timeout |
|-----|------|-----------------|---------|
| `miri` | Miri interpreter | Undefined behavior, uninitialized reads, data races | 45 min |
| `asan` | AddressSanitizer | Use-after-free, buffer overflows, stack overflows, memory leaks | 45 min |

### AddressSanitizer Budget

The `server` and `native-client` suites run in separate AddressSanitizer jobs, so a failure in one suite does not hide the other. The server suite needs more than 30 minutes on a
cold cache.

The 2026-12-24 [run 51684700939](https://github.com/Ambiguous-Interactive/signal-fish-server/actions/runs/51684700939) still had both suites in one job, with a cold cache. It
completed in 39.1 minutes:

- Server compile: 6m37s.
- Server suite: about 28 minutes.
- Native compile and suite: about 4 minutes, 378 passed.

The old 30-minute limit cancelled the 2026-11-02 [run 41376479803](https://github.com/Ambiguous-Interactive/signal-fish-server/actions/runs/41376479803) at 30m16s. The log shows no
failed test or sanitizer finding. The 45-minute budget leaves about 10 minutes for runner variance in the server suite.
`test_ci_safety_asan_timeout_covers_measured_job_budget` fails if the budget drops below 40 minutes.

### Triggers

- **Daily schedule** (02:00 UTC): heavy analysis against main (issue #512 — the #513 cohort pattern; next-day signal)
- **Manual dispatch**: on-demand diagnostics and debugging

Per-event push/pull-request triggers were removed: both analyzers re-run the library suite the per-event nextest lane already covers, measured at roughly 38 Linux runner-minutes
per eligible change (two Miri lanes plus ASan). The same trade-off applies to the macOS/Windows lint/nextest lanes, the instrumented coverage gate, and the MSRV full suite.

### Nightly Toolchain

Both jobs require nightly Rust (pinned to `nightly-2026-08-01` for reproducibility). The nightly pin follows the same strategy as `unused-deps.yml` — see the workflow header
comment for update criteria.

### Miri Scope

Miri runs on server library unit tests (`--lib`). This workflow excludes integration tests. Real networking and unsupported OS calls need separate runtime controls. Interpreting
async unit tests does not qualify OS behavior.

The workflow matrix partitions the library suite by module or exact test path. Its current lane names and exclusions live in `.github/workflows/ci-safety.yml`.
`scripts/run-miri-lane.py` lists the compiled tests, selects complete module paths or exact test paths, and runs exact test names. Each lane retains its selected-test manifest.
The scope checks reject gaps and overlap; a passing lane covers only its selected tests and interpreted schedules.

### Miri Lane Budget

The 2026-12-24 [run 51684700939](https://github.com/Ambiguous-Interactive/signal-fish-server/actions/runs/51684700939) passed all thirteen lanes. They ran each of the 2,164
compiled library tests once: 1,527 passed and 637 are ignored under Miri.

| Lane | Test step | Longest test |
| --- | ---: | ---: |
| `coordination` | 7m46s | 209.7s |
| `protocol` | 8m25s | 266.3s |
| `ready-state` | 9m38s | 518.3s |
| `core` | 10m24s | 305.3s |
| `server-maintenance` | 11m22s | 146.5s |
| `server` | 11m23s | 81.9s |
| `websocket` | 13m53s | 219.0s |
| `server-delivery` | 15m19s | 98.6s |
| `metrics-security` | 15m28s | 250.2s |
| `room-service` | 15m35s | 110.0s |
| `remaining` | 17m29s | 213.8s |
| `session-policy` | 19m01s | 482.5s |
| `deadline-scan` | 19m08s | 1,148.4s |

The same test can take twice as long on a slower runner. Split a lane before its measured test step exceeds 35 minutes; setup and runner variance use the rest of the 45-minute job
limit.

A test that is slow only because of its data size needs a smaller size under Miri: `if cfg!(miri) { .. } else { .. }`. Keep the full size in native runs, and keep each code path
in the Miri size. Before issue #2142, two such tests used 2,242s and 1,318s, and the `protocol` lane was cancelled on 16 nights.

Scheduled run 52884281787 on 2026-12-31 cancelled `session-policy` at the 45-minute job limit after 54 tests took 1,537s on a slower runner (about 2.4x the
2026-12-24 lane). The quadratic `shared_mesh_projection_preserves_filtered_edges_for_every_roster_shape` probe now uses the `[0, 1, 2, 16]` roster sizes under Miri
while native runs keep `[0, 1, 2, 16, 64, 255]`. The maintenance, departure-lifecycle, and start-publication tests moved to the disjoint
`session-policy-maintenance` lane by exact test path, and the runner matches exact test paths as well as module prefixes.

Do not put a wall-clock limit around interpreted work. A 5s limit in a relay test failed on most nights, because the interpreter needs 26s to 103s for that test.

### Miri Provenance Limit

Existing [#1501](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1501) tracks a warning in `parking_lot_core` 0.9.12. Its WordLock `LockState::queue_head` helper
converts an integer to a pointer. Miri warns that this exposed provenance can hide pointer bugs.

A fresh replay used the historical source `5a356611d34506d4973859501a33dd404efc4c44`, test binary SHA-256 `d069cdc16aa665c677240d156ff9e3ec181403f6da2da72dfc62b5b6513b6ecf`,
lockfile SHA-256 `091accdd9b53cb401cbe1a0c7c4c5bdd2299886734127eb5848a1ec09ac13958`, `nightly-2026-08-01`, the `x86_64-unknown-linux-gnu` interpreter target, and all 475 exact
historical test names. The replay used `-Zmiri-disable-isolation -Zmiri-seed=43 -Zmiri-preemption-rate=0.1`. The named race test emitted the warning at `word_lock.rs:320`, through
`WordLock::unlock`, `parking_lot.rs:607` (the hosted sample used 624), `DashMap::retain`, and `InMemoryRateLimiter::cleanup`. The selection completed 459 passed, 16 ignored, and
zero failed. Seeds 50 and 60/71/25/42, plus shuffle-first controls, did not reach the cast. The schedule values are local diagnostics, not CI settings.

The focused strict-provenance run rejected the same cast and exited 1. The standard run passed with the warning and exited 0. A warning-bearing pass therefore does not establish
strict provenance or absence of undefined behavior in untested paths. A warning-free seed does not qualify the path either; it only missed the cast.

Keep the real lock/race test and its assertions. Keep the current `-Zmiri-disable-isolation` flag, which permits host operations and does not silence this diagnostic. Do not add
`-Zmiri-permissive-provenance` to hide it. The [Miri flag reference](https://github.com/rust-lang/miri/blob/master/README.md) explains the difference between warning-bearing and
strict provenance modes.

Upstream [#541](https://github.com/Amanieu/parking_lot/issues/541) links the repair. Published [`parking_lot_core`
0.10.0](https://github.com/Amanieu/parking_lot/blob/1a5c3dd5c328b574234082e3ae4d8de078090d87/core/src/word_lock.rs) uses pointer-preserving operations but requires Rust 1.95. This
project pins Rust 1.94; DashMap 6.2.1 and parking_lot 0.12.5 also require the 0.9 series. The release is not a compatible lockfile update. Reassess after both caller constraints
and the toolchain support the replacement; then rerun the same test with strict provenance. Existing
[#1111](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1111) tracks this dependency watch. This records an analyzer limit, not a demonstrated runtime defect.

### ASAN Capacity Test Isolation

The two-player lossy capacity cell is sensitive to a 500 ms generator wake bound. Under AddressSanitizer, the full `cargo test` target runs four tests at once. One
sort-and-serialize unit test takes about nine seconds under ASAN. When that test runs with the capacity cell, the generator task can wake more than 500 ms late even though every
owed delivery is exact.

The retained failing job (40805116912/123222146507) records 960 ms of runqueue wait and a 500 ms late wake. A matched run on an unloaded host passes the unchanged cell. Eight
CPU-bound processes on one CPU reproduce the same `generator_saturated` verdict with 846-1272 ms of runqueue wait. No server or generator defect was observed in any matched
control. The exact hosted scheduler state is not recoverable. The physical cause remains unproven, and a server or generator defect is not ruled out. Host starvation is the
supported explanation, not a proved single-event cause.

Keep the workload, 500 ms bound, and delivery assertions unchanged. The heavy sort test shares `serial_test`'s lock with the live capacity cells so `cargo test` cannot overlap
them. Do not treat a starved-host failure as a product regression. Re-run the cell on an unloaded host and retain the runqueue evidence. This removes the known in-process overlap;
external host starvation can still invalidate a run.

### Viewing Results

Output artifacts are uploaded even when either gating analyzer reports a finding:

- `miri-output-<lane>` — Miri analysis output, per-test elapsed time, and the selected-test manifest for each workflow lane
- `asan-output-<suite>` — AddressSanitizer analysis output for each suite

Download these from the workflow run's Artifacts section in GitHub Actions.

### Promotion to Required Branch Protection

These checks are not promoted to required branch-protection checks, and the earlier promotion plan is retired by the #512 cohort decision: a check that only runs on the daily cron
cannot gate per-PR merges. The workflow still propagates both analyzers' failures and reports red, so a finding on main is always visible.

### Tests That Enforce This

| Test | What It Validates |
|------|-------------------|
| `test_ci_safety_workflow_has_required_jobs` | Both `miri` and `asan` jobs exist |
| `test_ci_safety_workflow_failure_policy_is_explicit` | Miri and AddressSanitizer are gating |
| `test_ci_safety_workflow_uses_pinned_nightly` | Pinned nightly toolchain is used |
| `test_ci_safety_workflow_is_periodic_not_per_event` | Schedule + dispatch only; per-event triggers stay removed |
| `test_ci_safety_workflow_uploads_artifacts` | Output artifacts are uploaded |
| `test_ci_safety_jobs_not_in_required_check_names` | Jobs are NOT in required check names |
| `test_ci_safety_workflow_artifact_uploads_always_run` | Upload steps use `if: always()` |
| `test_ci_safety_asan_timeout_covers_measured_job_budget` | ASan keeps at least the measured 40-minute budget |
| `test_analysis_nightly_version_consistency` | Analysis workflows and the devcontainer share one nightly pin |

## Architecture Decisions

### Why Data-Driven Tests?

Data-driven tests make it easy to add new test cases without duplicating code:

```rust
// Adding a new test case is just adding an entry to the array
let test_cases = vec![
    ("http://localhost", "Localhost URLs are placeholders"),
    ("https://github.com/owner/repo", "Generic placeholder pattern"),
    // Easy to add more cases here
];
```

**Benefits:**

- Easy to extend with new patterns
- Clear and maintainable
- Self-documenting test cases
- Reduces code duplication

### Why Separate Helper Scripts?

Helper scripts provide fast feedback during development:

**Benefits:**

- Faster than running full CI locally
- Can be integrated into editor workflows
- Provide more detailed output than CI
- Easy to run on specific files

**Design principle:** Scripts should be usable standalone and in CI.

### Why Pre-commit Hooks?

Pre-commit hooks catch issues before they reach CI:

**Benefits:**

- Immediate feedback (seconds vs minutes)
- Prevents broken commits from polluting history
- Saves CI resources
- Encourages good practices

**Design principle:** Hooks target <1 second and stop at the first concrete failure. They only run staged-file guards that are cheap and deterministic; link checks, markdown
linting, Rust formatting, clippy, and tests stay in agent workflow, local CI, and GitHub CI.

### Why Keep Link Checking Out of Pre-commit?

Link checks need broader repository context, optional external tools, and sometimes network access. Keeping them out of hooks preserves native Linux/macOS/Windows hook speed and
avoids dependency repair during commit.

**Benefits:**

- Hooks stay deterministic and sub-second for common staged changes
- Link checking can provide full diagnostics without blocking every commit
- Agent workflow and CI can run the right checker for the changed files
- Full external checks still run in CI

### Why File-based Counters in Shell Scripts?

Shell scripts use files to accumulate counters instead of variables:

```bash
# Use files to avoid bash subshell scope issues
COUNTER_FILE="$TEMP_DIR/counters"
echo "0 0 0 0" > "$COUNTER_FILE"

# Read and update counters
read -r total validated skipped failed < "$COUNTER_FILE"
total=$((total + 1))
echo "$total $validated $skipped $failed" > "$COUNTER_FILE"
```

**Reason:** Bash subshells (from pipes and while loops) cannot modify parent shell variables. Files persist state across subshells.

**Alternative considered:** Using process substitution (`< <(command)`), but file-based approach is more portable and debuggable.

## Extending the Test Suite

### Adding New Link Check Tests

1. Add test case to `test_lychee_excludes_placeholder_urls`:

    ```rust
    let test_cases = vec![
        // ... existing cases ...
        ("https://my-new-placeholder.com", "New placeholder pattern"),
    ];
    ```

2. Update `.lychee.toml` with the exclusion:

    ```toml
    exclude = [
        # ... existing exclusions ...
        "https://my-new-placeholder.com/*",
    ]
    ```

3. Run tests to verify:

    ```bash
    cargo test test_lychee_excludes_placeholder_urls
    ```

### Adding New Markdown Pattern Tests

1. Add test case to `test_markdown_common_patterns_are_correct`:

    ```rust
    let test_cases = vec![
        // ... existing cases ...
        (
            r"new_anti_pattern",
            "Description of the issue",
            "Suggested fix",
        ),
    ];
    ```

2. Run tests to verify:

    ```bash
    cargo test test_markdown_common_patterns_are_correct
    ```

### Adding New Workflow Validation Tests

1. Create new test function in `tests/ci_config_tests.rs`:

    ```rust
    #[test]
    fn test_my_new_workflow_validation() {
        let root = repo_root();
        let workflow = root.join(".github/workflows/my-workflow.yml");

        // Add validation logic
        assert!(workflow.exists(), "Workflow is missing");

        let content = read_file(&workflow);
        assert!(content.contains("expected-content"), "Missing required content");
    }
    ```

2. Run the test:

    ```bash
    cargo test test_my_new_workflow_validation
    ```

## Summary

This testing infrastructure provides defense in depth against CI/CD issues:

| Layer | Purpose | Speed | Coverage |
|-------|---------|-------|----------|
| **Pre-commit hooks** | Last-resort staged-file guards | <1s | Cheap checks on changed files |
| **Helper scripts** | Quick validation during development | <10s | Targeted checks on specific areas |
| **Unit tests** | Comprehensive validation | ~30s | All configuration and patterns |
| **CI workflows** | Final validation before merge | 5-10min | Full integration testing |

**Key principle:** Catch issues as early as possible, with progressively more thorough checks at each stage.

## References

- [Lychee Configuration Documentation](https://github.com/lycheeverse/lychee#configuration)
- [Markdownlint Rules](https://github.com/DavidAnson/markdownlint/blob/main/doc/Rules.md)
- [GitHub Actions Workflow Config](../.llm/skills/github-actions-workflow-config/SKILL.md)
- [CI CD Troubleshooting Categories](../.llm/skills/ci-cd-troubleshooting/references/diagnostic-workflow.md)

### Root timing evidence

The Linux root job records processor count, affinity, available cgroup CPU limits and counters, load, and CPU pressure before and after the root suite. The collector walks visible
cgroup v2 ancestors. A cgroup namespace can hide outer limits; the snapshots do not prove that no outer quota exists. The after-test step also runs on failure. Missing optional
kernel files are reported as unavailable. These snapshots do not measure per-test CPU usage.

The relay matrix prints each completed cell's full observation before checking its p99 limit. A failed limit therefore retains throughput, completion time, latency percentiles,
backpressure, and RSS. The limit and delivery checks stay the same. [#956](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/956) retains the historical hosted
latency observation and the controlled overlap results. The confirmed scheduling exposure was the separate `Package and API Validation` job's cold nested build running during the
`Nextest` job's clean matrix. `package-validation` now waits for `nextest`, so the two jobs cannot overlap. Within one nextest invocation the matrix also shares the
`process-spawning` group with the package verifier; both the group and the job edge are pinned. Five hosted clean-grid samples per OS on 2026-12-01 keep the 16-player p99 between
4,267 and 22,978 us (maximum sample 25,369 us) with zero backpressure. The historical 422,623 us observation remains unreproduced and is retained, not claimed as a current
regression.
