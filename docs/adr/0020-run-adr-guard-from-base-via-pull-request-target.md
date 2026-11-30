# ADR-0020: Run ADR Guard from the base branch via `pull_request_target`

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** supersedes ADR-0018, ADR-0000, `.github/workflows/adr-guard.yml`, `.github/scripts/check-adr-immutability.sh`, `.github/CODEOWNERS`

## Context

ADR-0018 enforces ADR immutability with a `pull_request` workflow that runs the checker script from the base branch. Under `pull_request`, however, the *workflow file itself* comes from the PR, so a PR can edit `adr-guard.yml` to skip or weaken the check. The usual mitigation is CODEOWNERS with required code-owner review. This project has a single maintainer, though, and GitHub does not allow approving your own PR, so that would block every change under `.github/`.

## Decision

We keep the immutability rules of ADR-0018 unchanged and change how the check is executed.

**Rules (unchanged from ADR-0018):**
- For an accepted ADR, the only permitted change is the Status line moving to `Deprecated`, or to `Superseded by ADR-XXXX` where ADR-XXXX exists.
- In-place edits are allowed only with the `adr-amend` PR label.
- Deletion and renaming are never allowed.
- New and `Proposed` ADRs can be edited freely.
- `task adr-check` runs the check locally.

**Execution (new):**
- The `ADR Immutability` job runs on **`pull_request_target`**. GitHub always takes this workflow definition from the base branch, and the job checks out the base SHA. As a result, both the workflow and the checker script are the trusted versions on `main`, and editing them in a PR has no effect on that PR's own check.
- The PR head is fetched only as git objects for diffing (`refs/pull/N/head`). No code from the PR is built or executed. The job has `contents: read` permission and does not persist credentials.
- The concurrency group is keyed by PR number, because under `pull_request_target` `github.ref` is the base branch.
- `.github/CODEOWNERS` assigns `.github/` to the maintainer for visibility. Required code-owner review stays **off** until there is a second maintainer.

Alternatives rejected:
- CODEOWNERS with required review: blocks a single-maintainer project.
- Keeping `pull_request`: the workflow can be tampered with from the PR.

## Consequences

- A PR cannot bypass the ADR check by editing CI files. Changes to the guard take effect only after they are merged.
- Future edits to `adr-guard.yml` must keep the invariant "never execute PR code". Running PR code under `pull_request_target` would expose a privileged context.
- Transition: the PR that introduces this change does not receive an `ADR Immutability` run. The old workflow on `main` has no `pull_request_target` trigger, and the new file in the PR has no `pull_request` trigger. That one PR must be merged with an administrator bypass after its checks are verified manually.
