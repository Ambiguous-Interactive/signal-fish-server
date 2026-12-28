---
name: update-changelog-keep-a-changelog
description: >-
  Add release notes in the repository's Keep a Changelog format. Use after a change is classified
  as user-visible and changelog-required.
---

# Update Changelog in Keep a Changelog Format

---

## When to Use

- Any user-visible feature, fix, change, deprecation, removal, or security update
- Any breaking behavior/API change
- Before handing work back to user

---

## When NOT to Use

- Internal-only CI/tooling/refactor/test updates with zero user impact
- Rewriting historical released notes

---

## Required Rules

1. Add entries under `## [Unreleased]` only.
2. Follow Keep a Changelog section names:
   - `Added`
   - `Changed`
   - `Deprecated`
   - `Removed`
   - `Fixed`
   - `Security`
3. Do not edit prior released version sections unless explicitly asked.
4. Use concise, user-centered language that states externally observable impact.
5. Mark breaking changes explicitly with `**Breaking:**`.
6. Do not add custom change categories outside Keep a Changelog.
7. Never add `Tests:` or `CI:` bullets. The changelog is release notes for
   users of the server; test pins, red-proof probes, and workflow changes
   are recorded in tests, PRs, and issues instead (issue #722).
8. Keep entries adjacent within each section: do not insert blank lines between
   entries. Preserve blank lines around section headings.
9. LENGTH LIMIT: one sentence per entry is the target; two sentences is the
   hard maximum. Name the change and its externally visible effect. Keep
   mechanics (seam names, counter names, lock orders, red proofs, internal
   budgets) in docs, tests, and the ledger — never in the changelog.
10. ONE LINE: keep each entry on one physical line. Do not add manual line
    breaks. Shorten the entry to fit the 180-column limit instead of wrapping
    it (issue #2059).

---

## Entry Template

```markdown
## [Unreleased]

### Added
- Add ...

### Changed
- **Breaking:** Change ...

### Fixed
- Fix ...

### Security
- Harden ...
```

Only include sections that have entries.

---

## Writing Guidance

- Start with an imperative verb: `Add`, `Change`, `Fix`, `Deprecate`, `Remove`.
- Keep bullets scannable; avoid internal implementation details.
- Prefer one primary bullet per user-facing change area.
- Include compatibility/migration notes for breaking changes.
- If adjusting an unreleased feature, update its existing unreleased bullet instead of creating noisy duplicates.

---

## Process

1. Open `CHANGELOG.md`.
2. Locate `## [Unreleased]`.
3. Add or update entries in correct section(s).
4. Remove empty section headers if none are used.
5. Re-read for user language and compatibility clarity.

---

## Good vs Bad

| Good | Bad |
| --- | --- |
| `- Fix WebSocket reconnect cleanup on abrupt disconnect.` | `- Refactor connection lifecycle code.` |
| `- **Breaking:** Change room code validation to reject lowercase.` | `- Update validation logic.` |
| `- Add server metric for active lobby count.` | `- Misc metrics updates.` |
| `- Fix the exhaustion close signal (#697).` | `- Tests: pin the exhaustion close (#697).` |

---

## Exit Checklist

- [ ] Change is user-visible and classified as changelog-required
- [ ] Entry added or updated under `[Unreleased]`
- [ ] Each entry stays on one physical line and fits 180 columns
- [ ] Keep a Changelog section names are used
- [ ] No custom non-standard section categories were introduced
- [ ] Breaking changes are clearly labeled
- [ ] No released historical section was edited unintentionally

---

## Related Skills

- [Classify User Visible Changes](../classify-user-visible-changes/SKILL.md) — Determine whether entry is required
- [Review Changelog Entries](../review-changelog-entries/SKILL.md) — Final quality gate
- [Documentation Standards](../documentation/SKILL.md) — Documentation completeness policy
