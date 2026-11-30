# ADR-0026: CI checks for ADR numbering and index consistency

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** ADR-0000, ADR-0020, ADR-0022, `.github/scripts/check-adr-immutability.sh`, PRs #9, #16, #17

## Context

ADR numbers are picked by hand as "the next free number". Parallel PRs picked the same number twice: #9 and #17 both took numbers that the open PR #16 had already chosen. Nothing caught this until a merge conflict appeared. The index in `docs/adr/README.md` is also maintained by hand, so a file's Status can silently drift from its index row. ADR-0020's guard only checks changes to accepted ADRs, not consistency across the whole set.

## Decision

We extend the ADR Guard check (still run from `main` via `pull_request_target`, ADR-0020). On every PR, it also validates the ADR set as it will be after the PR:

- Each ADR number is used by exactly one file.
- The first line of each file is `# ADR-NNNN:`, matching the file name.
- Each ADR has a `- **Status:**` line.
- Each ADR is listed in `docs/adr/README.md`, and the row's status equals the file's status. Links and the `ADR-` prefix are ignored when comparing, so `Superseded by [ADR-0020](…)` matches `Superseded by 0020`.
- Each index row links to an existing file.

When `main` moves and a number collides, the later PR renumbers to the next free number and updates its references.

Alternatives rejected:
- Date- or hash-based ADR IDs: avoid collisions but make references harder to read and break the existing scheme.
- A bot that reserves numbers: too heavy for this project.

## Consequences

- Number collisions and index drift fail CI before merge instead of being found by review.
- These checks take effect only once this change is on `main`, because the guard runs the base-branch script.
- Gaps in numbering are allowed. Contributors may still need to rebase and renumber when parallel ADR PRs race.
