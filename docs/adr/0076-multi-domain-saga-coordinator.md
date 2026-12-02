# ADR-0076: Multi-domain Saga coordinator with shadow staging and reverse compensation

- **Status:** Accepted
- **Date:** 2026-12-02
- **Related:** ADR-0001 (macaroon capabilities), ADR-0002 (side-effect levels and approval gate), ADR-0003 (single-writer per-domain store), ADR-0005 (`ShadowBranch` isolation), ADR-0041 (attested approvals), ADR-0059 (cross-domain history prerequisites), `architecture_docs_part2.md` §7, `TODO.md` `feat/multi-domain-saga`

## Context

Penumbra runs an independent single-writer `OsCoreStore<D>` per domain so state transitions never contend on cross-domain locks (`architecture_docs_part2.md` §7, ADR-0003). Operations that span multiple domains (for example, updating workspace release metadata while committing VFS artifacts) cannot use blocking two-phase locks across stores, and once an earlier domain has committed to `Main` or executed an async `Effect`, a failure in a later domain cannot be undone by dropping a `ShadowBranch` alone.

## Decision

We coordinate cross-domain transactions with a two-phase **Shadow-Staged Saga** split between pure planning in `penumbra_core::saga` and async orchestration in `penumbra_store::saga`:

1. **Pure Saga model and recovery planner (`penumbra_core::saga`):**
   - `SagaStepSpec` pairs a forward MCP tool call (`forward_tool`, `forward_args`) on a named domain with an explicit compensating tool call (`compensation_tool`, `compensation_args`) and an optional `pin_base_revision` flag.
   - `plan_failure_recovery(steps, failed_step, failed_after_main_commit)` is a pure, Miri-verified function returning `RecoveryPlan`:
     - uncommitted `Staged` branches are scheduled for zero-cost `reject_branch` rollback, and
     - already-committed steps (`0..failed_step`, plus `failed_step` itself when its state committed to `Main` before its async `Effect` failed) are scheduled for compensation in **strict reverse order**.

2. **Type-erased `SagaParticipant` and `SagaCoordinator` (`penumbra_store::saga`):**
   - `StoreHandle<D>` implements `SagaParticipant` for any `D: StateDomain`, allowing a single `SagaCoordinator` to hold heterogeneous domain stores without coupling their Rust types. Duplicate domain targets within a single saga are rejected up front so each domain has at most one staged branch in the saga.
   - **Preflight capability check (Invariant §0.1):** before dispatching step 0, every step's `forward` *and* `compensation` calls are parsed via `D::parse_mcp_call` and checked against the caller's `CapabilityToken` (`permits_tool`). An agent that lacks permission to compensate a domain is never allowed to start the saga.
   - **Phase 1 — Shadow staging (`stage_saga`):** dispatches each forward action via `dispatch_agent` into a per-domain `ShadowBranch`. If step `k` fails to stage, steps `0..k` are still isolated in `ShadowBranch`es and are discarded via `reject_branch` with zero `Main` mutation and zero compensating writes. If any staged branch enters `AwaitingApproval` (`Irreversible` or risk-escalated), the saga pauses in `SagaStatus::AwaitingApproval` (Invariant §0.4).
   - **Phase 2 — Ordered commit, effect completion, and reverse compensation (`commit_saga`):**
     - Commits steps `0..N` in order, using `approve_branch_with_signer` when a hardware/software `ApprovalSigner` is supplied (preserving ADR-0041 attestation on every irreversible branch) and awaiting `StoreEvent::EffectCompleted` whenever an async `Effect` is dispatched.
     - If step `k` fails during branch commit (for example, `RevisionMismatch` or concurrent `BranchConflicted`) or its async `Effect` completes with `succeeded == false`, the coordinator executes `plan_failure_recovery`: it rejects remaining staged branches and dispatches + commits each compensating action in reverse order under the caller's token and approver context. If a compensating step itself fails, the saga transitions to `SagaStatus::CompensationFailed` recording both the original failure and the failed compensation index for human intervention.

Rejected alternatives:

- **Blocking two-phase commit (2PC) holding locks across `OsCoreStore` actors.** Stalls single-writer event loops across domains and risks deadlock if two coordinators lock domains in different orders.
- **Compensating with ambient `Origin::System` privileges.** Violates Invariant §0.1; a crafted compensation payload could perform actions the agent's `CapabilityToken` never authorized.
- **Skipping the `ShadowBranch` staging phase and executing directly against `Main`.** Forces compensating writes even for simple guard or capability failures on later steps and bypasses `Secure Chrome` preview/approval of `Irreversible` steps.

## Consequences

**Positive**

- Early failures in Phase 1 roll back cleanly by dropping `ShadowBranch`es with zero `Main` noise on any domain.
- Late failures in Phase 2 (concurrent conflict at commit time or async `Effect` failure) automatically unwind earlier committed domains in reverse order while rejecting untouched staged branches.
- Hardware-attested human approval (ADR-0041) and `CapabilityToken` verification (ADR-0001) remain enforced on every participating store.
- Pure recovery planning is verified directly under Miri in `penumbra_core`.

**Negative / follow-up**

- Saga state is currently held in memory inside `SagaCoordinator`; persisting in-flight saga logs across coordinator crashes belongs to the native version-history / persistence work (ADR-0059).
- Compensation is semantic (appending inverse actions to `Main` logs) rather than rewriting history, matching Penumbra's append-only replication log (ADR-0044).
