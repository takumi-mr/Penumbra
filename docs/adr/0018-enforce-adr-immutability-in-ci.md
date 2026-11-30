# ADR-0018: Enforce ADR immutability in CI

- **Status:** Superseded by [ADR-0020](0020-run-adr-guard-from-base-via-pull-request-target.md)
- **Date:** 2026-11-30
- **Related:** ADR-0000, ADR-0014, `AGENTS.md` §5, §7, `.github/workflows/adr-guard.yml`, `.github/scripts/check-adr-immutability.sh`

## Context

ADR-0000 says accepted ADRs are not rewritten, but a rule that only lives in documentation is easy to break. This is especially true for AI agents editing many files at once. An edited ADR silently loses the record of what was decided at the time. We also need a narrow, explicit path for typo and broken-link fixes, which a script cannot tell apart from substantive edits.

## Decision

We will enforce ADR immutability with a required CI check (`ADR Guard / ADR Immutability`) that runs on every PR to `main`.

- For each `docs/adr/NNNN-*.md` file whose Status is `Accepted` at the merge base:
  - The only permitted change is the Status line moving to `Deprecated`, or to `Superseded by ADR-XXXX` where ADR-XXXX exists in the PR.
  - Any other edit, deletion or rename fails the check.
- The **`adr-amend` PR label** allows in-place edits for typo and link fixes. These are reported as warnings. Deletion and renaming are still rejected.
- New ADRs and `Proposed` ADRs can be edited freely.
- The workflow has no path filter, so the required check always reports. It re-runs when labels change. It executes the checker script **from the base branch** when one exists, so a PR cannot weaken the check that applies to it.
- `task adr-check` runs the same check locally against `origin/main`.

Alternatives rejected:
- No label escape hatch (option A): simpler, but typo fixes would need a new ADR.
- Review via CODEOWNERS only: depends on human attention and does not block automatically.

## Consequences

- Accepted ADRs can no longer change by accident. Changing a decision requires a new ADR.
- Anyone who can apply labels can use `adr-amend`. Its use should be checked in review.
- A PR can still modify `.github/workflows/adr-guard.yml` itself. Adding CODEOWNERS for `.github/` is recommended as a follow-up.
- `ADR Immutability` must be added to the branch protection's required status checks. This is a manual repository setting.
