# Every Dependabot Pull Request Red on `Dependency Audit`

## Symptom

All Dependabot pull requests fail `Dependency Audit`, `Enable auto-merge for
Dependabot PRs`, and `Required PR Result`. `main` push CI fails the same way.
Every other job passes.

## Root Cause

`Dependency Audit` runs `cargo audit --file` against every tracked lockfile.
The exact-release fixture graphs (`third_party/webrtc`, `third_party/rtc`,
`third_party/rtc-sctp`, `clients/fortress`, `clients/fortress-wasm`) had no
Dependabot coverage, so a new transitive advisory stayed in those locks
forever. One stale lock fails the job for every pull request.

The 2026-11 trigger was `url` 2.5.8 (RUSTSEC-2026-0592). It was present in the
root, native, fuzz, and all three `third_party` locks.

The encoding lane has a second trap. `benches/encoding/Cargo.lock` and
`cross_language.py` are hashed into the recorded `environment.json`. Any
dependency bump there used to fail `--verify-recorded` replay.

The fixture coverage has a third trap. `lockfile-only` stops Dependabot from
editing a pinned manifest, but it still proposes newer compatible releases of
transitive dependencies. The RTC fixtures and the native client patch a
published 0.21.1 graph with local 0.21.1 repairs; a 0.21.2 `rtc-*` lock entry
bypasses those patches and cannot be qualified. Before the holds below, the
weekly job recreated unmergeable 0.21.2 PRs (for example #1797).

## Diagnosis

List the tracked lockfiles with `git ls-files -- Cargo.lock ':(glob)**/Cargo.lock'`.
This includes both Fortress clients. Check which lockfiles contain the affected
crate and version.

## Fix

1. For each affected lockfile, run
   `cargo update --manifest-path path/to/Cargo.toml -p crate@affected --precise fixed`.
   Use the manifest next to the lockfile and substitute the crate and versions.
2. Keep `versioning-strategy: lockfile-only` and `allow: [{dependency-type: all}]`
   on exact-release fixtures. This lets Dependabot update transitive lock
   entries and keeps the manifests pinned.
3. Hold a qualified release line with `ignore` + `update-types` for the
   patched packages (`rtc`, `rtc-*`, and `webrtc` in `/clients/native`,
   `/third_party/rtc`, `/third_party/rtc-sctp`, and `/third_party/webrtc`).
   Do not use `versions` holds; `update-types` holds only version updates, so
   security updates still run. Remove the hold only when the fixture is
   requalified.
4. Replay saved encoding samples against their recorded Rust wire output. Run
   the live encoding check to verify wire agreement with current dependencies.
5. Cover every Python requirements directory with a `pip` job. The docs
   workflows install `requirements-docs.txt`; without this job the docs stack
   drifts while every Cargo, npm, and Actions job reports "nothing to update".

## Verify

```bash
(
  set -eo pipefail
  git ls-files -- Cargo.lock ':(glob)**/Cargo.lock' |
    while IFS= read -r lockfile; do
      cargo audit --file "$lockfile"
    done
  cargo deny --manifest-path Cargo.toml --all-features check
)
```

The audit block stops on the first failed check. Run the live encoding check
with `python3 benches/encoding/cross_language.py --check` and replay a saved
cohort with `python3 benches/encoding/cross_language.py --verify-recorded <cohort>`.

Tests: `test_dependabot_cargo_directories_cover_every_automated_package`,
`test_qualified_rtc_fixture_locks_stay_on_the_held_release_line`,
`test_dependabot_pip_directories_cover_every_requirements_file`, and
`python3 benches/encoding/test_cross_language.py`.

## Live check — 2026-12-03

All 15 Dependabot update jobs ran at 04:07 UTC on `main` `d9791142`. Every job
succeeded. The Cargo and npm jobs logged "Nothing to update" or "No update
needed"; the three RTC fixture jobs logged `All updates for rtc-* were
ignored`, so the holds apply. Logs: run `47032852743` (`/third_party/rtc`),
run `47032850948` (`/clients/native`), run `47032851340` (`/`).

No update PR appeared because the tracked Cargo and npm graphs were current at
that commit. Silence alone does not mean Dependabot is broken. Check the update
job logs and `cargo outdated` before changing configuration.

The one uncovered graph was `requirements-docs.txt`. No pip job existed, so
`pymdown-extensions` stayed at 12.3 while 13.1.2 was current. The pip job below
and the inventory test close that gap. The docs workflows use Python `3.x`, so
the 13.1 release's `>=3.11.5` floor is satisfied in CI.

## Verified

2026-12-03: Dependabot PR #1855 (encoding `@types/node` 26.6.11) was rebased
onto main; all 22 checks passed, including `Dependency Audit`, and the PR
squash-merged as `3504ed68`. The fixture-hold red control removed the
`/third_party/rtc` hold and failed the coverage test with the directory absent
from the observed set; the restored configuration passes all eight Dependabot
configuration tests plus the qualified-line lock control.

## Related

- [CI CD Troubleshooting Ecosystem](ecosystem-and-toolchains.md)
- [Supply Chain Audit Policy](../../supply-chain-security/SKILL.md)
