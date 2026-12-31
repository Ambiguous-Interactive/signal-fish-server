---
name: documentation
description: >-
  Write and maintain accurate project documentation, changelogs, API docs, examples, and drift
  guards. Use when documentation changes, public behavior needs explanation, or docs must be
  kept synchronized with code and protocol behavior.
---

# Documentation Standards

Read [Accuracy and Drift](references/accuracy-and-drift.md) when documentation describes protocol
behavior, configuration, generated examples, or another source of truth that can change separately.

---

## When to Use

- After implementing any feature or bugfix
- Updating API documentation or doc comments
- Writing or updating CHANGELOG entries
- Updating READMEs or architecture docs
- Reviewing documentation completeness

---

## When NOT to Use

- Writing test documentation (see [Testing Core Patterns](../testing/SKILL.md))
- Formatting/linting docs (see [Mandatory Workflow](../mandatory-workflow/SKILL.md))

---

## TL;DR

- Every feature/bugfix requires documentation updates across all relevant locations.
- Code samples in docs must compile and run correctly.
- Move long/reusable examples to `.llm/code-samples/` and reference them from markdown.
- CHANGELOG uses [Keep a Changelog](https://keepachangelog.com/) format under `[Unreleased]`.
- Doc comments explain "why", include examples, and use `@since`/`Added in v2.x` annotations.
- Use changelog workflow skills in order: classify -> update -> review.

---

## What Must Be Updated

| Documentation Type    | Location                        | When to Update                      |
| --------------------- | ------------------------------- | ----------------------------------- |
| **README**            | `README.md`, `sdks/*/README.md` | User-facing features, setup changes |
| **API docs**          | `///` doc comments in Rust      | Public APIs, trait methods          |
| **Code samples**      | Docs, READMEs, examples/        | Any API changes                     |
| **CHANGELOG**         | `CHANGELOG.md`                  | ALL user-facing changes             |
| **Architecture docs** | `docs/`                         | Structural changes                  |

---

## Documentation Quality Standards

- **Clear and succinct** — Get to the point; no filler
- **Correct code samples** — Every sample must compile/run; test them
- **Explain the "why"** — Not just what it does, but why you'd use it
- **Note new behavior** — Clearly indicate when behavior is new or changed
- **Version annotations** — Use `@since`, `Added in v2.x`, etc.

---

## Rust Doc Comment Template

```rust
/// Creates a new room with the specified configuration.
///
/// # Arguments
/// * `config` - Room configuration including max players and timeout
///
/// # Errors
/// Returns `RoomError::InvalidConfig` if max_players is 0 or exceeds 100
///
/// # Example
/// ```
/// let config = RoomConfig::new().max_players(4);
/// let room_code = server.create_room(config).await?;
/// ```
///
/// _Added in v2.3.0_
pub async fn create_room(&self, config: RoomConfig) -> Result<RoomCode, RoomError>
```

---

## CHANGELOG Format

Use [Keep a Changelog](https://keepachangelog.com/) format:

```markdown
## [Unreleased]

### Added
- Add spectator mode for rooms (#234)

### Changed
- Increase room timeout from 30s to 60s (breaking)

### Fixed
- Fix WebSocket connection leak on abnormal disconnect (#245)

### Security
- Fix authentication bypass in admin API (#250)
```

**Rules:**

- Add entries under `[Unreleased]` during development
- Use imperative mood ("Add feature X", not "Added feature X") — section headers use past tense per Keep a Changelog
- Reference issue/PR numbers; mark breaking changes explicitly
- Use [Classify User Visible Changes](../classify-user-visible-changes/SKILL.md) before writing entries
- Use [Update Changelog Keep A Changelog](../update-changelog-keep-a-changelog/SKILL.md) to author entries
- Use [Review Changelog Entries](../review-changelog-entries/SKILL.md) as final changelog QA gate

### Changelog Gate Classification

The changelog gate decides whether a PR requires a `CHANGELOG.md` entry.
Files classified as **internal** (CI, tests, tooling) are exempt; all other
files are **non-internal** and require a changelog entry.

Classification is determined by `is_internal_path()` in
`scripts/check-doc-consistency.sh`. The same pattern set is maintained in four
locations for dependency-bump detection and drift prevention:

| Location | Artifact |
|------------------------------------------------|--------------------------------------------------|
| `scripts/check-doc-consistency.sh`             | `is_internal_path()` shell function              |
| `.github/workflows/ci.yml`                     | `dep-detect` step `case` statement               |
| `tests/ci_config_tests.rs`                     | `SHARED_INTERNAL_PATH_PATTERNS` constant + test  |
| `.github/test-fixtures/test-doc-consistency.sh` | `INTERNAL_PATHS` / `NON_INTERNAL_PATHS` arrays   |

**All four must stay in sync.** The data-driven test in `ci_config_tests.rs`
fails if the pattern sets in the script and CI workflow diverge.

**Adding a new internal path pattern:**

1. Add the pattern to `is_internal_path()` in `scripts/check-doc-consistency.sh`.
2. Add the same pattern to the `dep-detect` case statement in `ci.yml`.
3. Add the pattern to `SHARED_INTERNAL_PATH_PATTERNS` in `ci_config_tests.rs`.
4. Add example paths to the test fixture's `INTERNAL_PATHS` array.
5. Run `cargo test` — the sync test will catch any mismatch.

**Pattern naming conventions for `docs/` prefixes:**

- CI/infrastructure docs: `ci-cd-`, `test-`, `git-hooks-`, `hooks-`, `pre-commit-`
- User-facing docs: product-relevant names (no special prefix)

Only docs matching an infrastructure prefix are internal. A new `docs/` file
with a product-relevant name (e.g., `docs/room-management.md`) is non-internal
and will require a changelog entry.

---

## Markdown Quality Standards

All fenced code blocks MUST have a language identifier (`bash`, `rust`, `json`, `yaml`, `toml`, `text`).

Tables must have consistent column alignment:

```markdown
| Column | Description | Example |
|--------|-------------|---------|
| Foo    | First item  | abc     |
```

### Local Validation

```bash
# Check all markdown files
./scripts/check-markdown.sh

# Auto-fix issues where possible
./scripts/check-markdown.sh fix

# Validate version/changelog/protocol doc consistency
./scripts/check-doc-consistency.sh
```

Install the pinned rumdl version for local checks:
`cargo binstall --locked --disable-strategies quick-install,compile "rumdl@$(cat .rumdl-version)"`

Git hooks are last-resort staged-file guards and do not run markdownlint.
Run markdown checks through agent workflow, local CI, or GitHub CI.

### README Badge Consistency

For README Shields badges (`https://img.shields.io/...`), enforce a consistent
visual style by including `style=for-the-badge` on every badge URL.
This rule is conditional: if no Shields badges are present, the check still passes.
Matches inside fenced code blocks, inline code spans, and HTML comments are
examples. They do not count as badges and do not need the style parameter.
Use strict mode only when repository policy explicitly requires at least one badge:
`./scripts/check-readme-badges.sh --require-at-least-one README.md`.

Validate locally with:

```bash
./scripts/check-readme-badges.sh README.md
```

### Common Markdown Linting Issues

| Rule  | Issue                                    | Fix                                              |
|-------|------------------------------------------|--------------------------------------------------|
| MD040 | Code block missing language identifier   | Add language after opening backticks             |
| MD013 | Line too long                            | Break lines above 180 (or disable for technical docs) |
| MD031 | Missing blank lines around code blocks   | Add blank line before and after code blocks      |

---

## Writing Style: Simplified Technical English (STE)

Write all user-facing text in Simplified Technical English: short, simple,
direct, and extremely brief. The canonical scope list (which texts this
covers) lives in `.llm/context.md` under "Writing Style for User-Facing Text".

- Extremely short. A few sentences is the maximum. No fluff, no verbosity.
- PR descriptions: a FEW SHORT SENTENCES total — why (the problem), what
  (one-line bullets), and the template's before/after and runtime/allocation
  tables. No coverage notes or implementation narratives; detail belongs in
  the linked issue.
- CHANGELOG entries: ONE sentence (two maximum), on one physical line without
  manual wrapping — the change and its externally visible effect.
- Answer "how": what changed and what to do next. For PR descriptions, also
  answer "why" and "what", in a few sentences, and follow
  [Show PR Changes](../show-pr-changes/SKILL.md).
- Short sentences. One idea per sentence. Active voice. Common words.
- Lists for steps. No idioms, jokes, or marketing language.

Simple text is faster to read and harder to misread, for non-native readers
and for operators under pressure.

---

## Spelling Consistency: American English

Use **American English** consistently across all source files, CI workflows, and documentation.

| British (do NOT use) | American (use this) |
|----------------------|---------------------|
| behaviour            | behavior            |
| colour               | color               |
| initialise           | initialize          |
| organise             | organize            |
| serialise            | serialize           |
| uninitialised        | uninitialized       |

### Enforcement

1. **`.typos.toml`** — Automatically catches British spellings and suggests American equivalents.
2. **`test_no_british_english_spellings`** in `tests/ci_config_tests.rs` — Scans all `.rs`, `.yml`,
   and `.md` files for common British spellings with file path, line number, and replacement.

Lines containing URLs (`http://`, `https://`) are excluded from the spelling scan.
The test file itself (`ci_config_tests.rs`) is excluded as it contains British spellings as test data.

---

## Documentation Checklist

After every feature/bugfix:

- [ ] Updated relevant `///` doc comments with examples
- [ ] Code samples compile and run correctly
- [ ] User-visible scope classified (see [Classify User Visible Changes](../classify-user-visible-changes/SKILL.md))
- [ ] CHANGELOG entry added under `[Unreleased]` using Keep a Changelog sections
- [ ] CHANGELOG entry reviewed (see [Review Changelog Entries](../review-changelog-entries/SKILL.md))
- [ ] README updated if user-facing
- [ ] New behavior clearly marked as new
- [ ] Markdown files pass linting (`./scripts/check-markdown.sh`)
- [ ] Version/changelog/protocol docs pass consistency checks (`./scripts/check-doc-consistency.sh`)
- [ ] README Shields badges include `style=for-the-badge` (`./scripts/check-readme-badges.sh README.md`)
- [ ] If enforcing a minimum badge count, run strict mode (`./scripts/check-readme-badges.sh --require-at-least-one README.md`)
- [ ] All code blocks have language identifiers
- [ ] Technical terms added to `.typos.toml` if needed
- [ ] All text uses Simplified Technical English: extremely short, simple, direct
- [ ] All text uses American English spellings (not British)
