# ADR-0005: Copy-on-write `ShadowBranch` isolation with auto-rebase

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `architecture_docs_part2.md` §6.2, `store.rs`, `runtime_model.rs`, ADR-0002, ADR-0004

## Context

An agent's reversible changes must be previewable and discardable without touching `Main`. While a branch waits for approval, a human may keep editing `Main`. We need to keep agent work that still holds, and discard agent work whose preconditions are no longer true.

## Decision

- Agent `Reversible` actions fork a `ShadowBranch` from `Main` in O(1), using persistent data structures. Each branch records its `action_log`, its semantic `StateDiff` against `Main`, and an optional `pending_effect`.
- Whenever `Main` advances (human action, approval, or effect completion), the store **auto-rebases** every branch. It replays `action_log` on the new `Main`, re-checking each action's `#[guard]`, then re-checks and refreshes the pending effect.
  - If the guards still pass, the diff is refreshed and the branch keeps its place in line.
  - If any guard fails, the branch is discarded and `StoreEvent::BranchConflicted` is emitted so that the agent re-plans.
- Approval swaps `Main` for the branch draft in O(1) and dispatches the pending effect. An optional `expected_base_revision` check guards against approving a stale preview. Rejection drops the branch at no cost.

Alternative rejected: textual or field-level three-way merge. It cannot express domain preconditions, which guards can.

## Consequences

- Rejecting a branch is free, and `Main` is never corrupted by agent experiments.
- Agents must tolerate their branches being discarded when they conflict.
- Every `Main` change costs O(branches × actions) in replay work, so long-lived branches with large logs become expensive.
