---
name: show-pr-changes
description: >-
  Write pull request descriptions with a before/after table and measured runtime and allocated
  bytes. Use when opening or editing any pull request.
---

# Show PR Changes

Every pull request description shows the difference it makes. Start with the
[pull request template](../../../.github/pull_request_template.md).

## Required Tables

Place both tables after the **What** bullets and before the issue reference.

### Before/After

| Situation | Before | After |
| --- | --- | --- |
| The situation a reader recognizes | What happened before | What happens after |

- Add one row for each distinct change a reader can notice. Group related changes into one row
  so the table stays at five rows or fewer.
- Name each row after the situation, not a class, command, or file.
- Keep each cell to a few words. Link a picture, recording, or issue when words are not enough.
- Describe the observable difference, not the implementation.
- If a side cannot be shown, say so. Do not leave the row out.

### Performance

Add this table for runtime, allocation, memory, throughput, or artifact-size changes.
For a change with no runtime path, still keep the table and write
`No runtime or allocation change` on each side.

| Case | Runtime before | Runtime after | Allocated before (bytes) | Allocated after (bytes) |
| --- | --- | --- | --- | --- |
| The workload measured | 12.4 µs | 11.8 µs | 3,456 B | 3,200 B |

- Use the same case, input, command, and environment on the base and the final head.
- If one side cannot run the workload, for example a new endpoint absent from the base
  revision, write `Unavailable: <reason>` for that side and still measure the other side.
- Report runtime with units and allocated bytes with units or exact byte counts.
- Add one line below the table that names the host, toolchain, workload, and run count or
  aggregation rule.
- Include a slower or larger case if one exists. Do not show only wins.
- Use the repository measurement path for the change. Do not guess or extrapolate numbers.
- Documentation and tooling changes that do not touch a runtime path use
  `No runtime or allocation change` instead of invented measurements.

## Review

Before opening or editing a pull request, check that both tables are present, use plain
language, and match the diff. Recheck them after review fixes change the head.

---

## Related Skills

- [Documentation Standards](../documentation/SKILL.md) — Documentation completeness policy
