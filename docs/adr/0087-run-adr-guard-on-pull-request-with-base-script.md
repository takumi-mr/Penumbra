# ADR-0087: Run ADR Guard on pull_request using the base-branch checker script

- **Status:** Accepted
- **Date:** 2026-12-04
- **Related:** supersedes [ADR-0020](0020-run-adr-guard-from-base-via-pull-request-target.md), ADR-0018, ADR-0027, `.github/workflows/adr-guard.yml`, `.github/scripts/check-adr-immutability.sh`, `.github/CODEOWNERS`

## Context

ADR-0020 moved `ADR Guard` to `pull_request_target` so a pull request could not weaken either `.github/workflows/adr-guard.yml` or `.github/scripts/check-adr-immutability.sh` while evaluating itself. At the same time, it kept required `CODEOWNERS` review disabled because this repository has a single maintainer and GitHub does not allow approving one's own PR.

GitHub's December 2026 execution restrictions and default blocks on `pull_request_target` prevent `ADR Guard` from running reliably on pull requests, leaving the required `ADR Immutability` status check stuck.

## Decision

We keep the ADR immutability and consistency rules of ADR-0018 and ADR-0027 unchanged, and move `ADR Guard` to `pull_request` while still executing the base branch's checker script:

- **Workflow trigger and permissions:** `.github/workflows/adr-guard.yml` triggers on `pull_request` (`branches: [main]`, `types: [opened, synchronize, reopened, labeled, unlabeled]`) with `permissions: contents: read` and `persist-credentials: false`, keeping the job name `ADR Immutability` unchanged so branch protection rulesets continue matching it.
- **Base-branch checker execution:** The workflow checks out the repository with `fetch-depth: 0`, ensures both `BASE_SHA` and `HEAD_SHA` commits are present, extracts `BASE_SHA:.github/scripts/check-adr-immutability.sh` via `git show` into a temporary file created with `mktemp`, and runs it under `set -euo pipefail` against `"$BASE_SHA" "$HEAD_SHA"`. This shares a single script with `task adr-check` while preventing PR-side edits to `check-adr-immutability.sh` from bypassing the check on that PR.
- **Code owner visibility:** `.github/CODEOWNERS` retains `/.github/ @takumi-mr` for visibility; required code-owner review remains off until a second maintainer joins.

**Alternatives rejected:**

- **Keeping `pull_request_target`:** Blocked or skipped under GitHub's `pull_request_target` restrictions.
- **Enabling required `CODEOWNERS` review immediately:** Deadlocks a single-maintainer repository because GitHub rejects self-approvals.
- **Running the PR checkout's `.github/scripts/check-adr-immutability.sh` directly:** Lets a PR disable or alter the checker script that evaluates it.
- **Inlining the script into `adr-guard.yml`:** Duplicates checker logic already maintained for `task adr-check`, and personal-account repositories lack Enterprise workflow-ruleset protection anyway.

## Consequences

- `ADR Immutability` runs normally on every PR (including fork PRs and the PR introducing this change) without changing the required status check name.
- Edits to `.github/scripts/check-adr-immutability.sh` in a PR still take effect only after merging to `main`.
- Because `pull_request` reads the workflow YAML from the PR head, a PR editing `.github/workflows/adr-guard.yml` itself uses the PR's workflow definition; `.github/` changes remain flagged via `CODEOWNERS` and can be enforced with required code-owner review or Organization/Enterprise workflow rulesets once another maintainer or org tier is present.
