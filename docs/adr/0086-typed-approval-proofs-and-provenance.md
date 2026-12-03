# ADR-0086: Typed approval proofs and approval provenance records

- **Status:** Accepted
- **Date:** 2026-12-03
- **Related:** AGENTS.md invariants 1 and 4, ADR-0001 (capability tokens), ADR-0041 (attested approvals), ADR-0061 (delegated approval to supervisor agents, proposed), ADR-0081 (VFS commit DAG history), `TODO.md` `feat/approval-proofs`

## Context

`ADR-0061` stages delegated branch approval for supervisor agents. Today, `Envelope::ApproveBranch` carries only a human user id and an optional device `ApprovalAttestation` (ADR-0041). To support supervisor agents safely without weakening capability isolation or human-in-the-loop guarantees:

1. `ApproveBranch` must carry a typed proof distinguishing human approvals (with device attestation when required) from supervisor agent approvals (backed by a bounded capability token and a deterministic policy evaluation record).
2. Wildcard worker tokens (`"*"`) must not grant or attenuate into branch-approval authority (`approve_branch` / `reject_branch`).
3. Live capability token secrets must never be serialized into replicated state or commit history (invariant 1).
4. `Irreversible` branches must continue to require human approval (invariant 4).

## Decision

We implement the first stage (`feat/approval-proofs`) of `ADR-0061` across `penumbra_capability`, `penumbra_core`, `penumbra_vfs`, and `penumbra_store`:

- **Privileged approval actions and approver caveats (`penumbra_capability`).**
  - Define `ACTION_APPROVE_BRANCH = "approve_branch"` and `ACTION_REJECT_BRANCH = "reject_branch"`. Wildcard `"*"` never matches or attenuates into these actions; only tokens explicitly minted with them grant approval authority.
  - Add `Caveat::MaxRiskScore(u8)` and `Caveat::AllowedDomains(BTreeSet<String>)` with monotonic narrowing in `attenuate` and enforcement via `EffectiveGrant`.
  - Expose `CapabilityToken::scope_digest()` (SHA-256 of non-secret token scope, excluding `signature`).

- **Typed `ApprovalProof` and `ApprovalRecord` (`penumbra_core::approval`).**
  - `ApprovalProof` is either `Human { user_id, attestation }` or `Agent { agent_id, token, policy_evaluation }`. It intentionally omits `Serialize`/`Deserialize` and redacts `token.signature` in `Debug` so live secrets cannot leak into state or logs.
  - `PolicyEvaluationRecord` records `policy_id`, `policy_version`, `inputs_digest` (bound to `ShadowBranch::evaluation_digest()`, hashing domain, branch id, base revision, action log, diff, escalation, and pending effect), `verdict` (`Approve | Escalate | Reject`), and bounded `rationale` (<= 4096 bytes).
  - `Provenance` gains `approvals: Vec<ApprovalRecord>` capturing non-secret approval metadata (approver kind and id, token id and scope digest, device id and signature digest, policy evaluation record, and escalation flag). `VfsDomain`'s `Commit::compute_id` includes `approvals` so commit ids, Merkle leaves, and replicas cover every approval record.

- **Store enforcement (`penumbra_store`).**
  - `Envelope::ApproveBranch` now carries `proof: ApprovalProof` (keeping `approve_branch`, `approve_branch_attested`, and `approve_branch_with_signer` as ergonomic `Human` wrappers, alongside `approve_branch_with_proof` and `approve_branch_as_agent`).
  - For `Agent` proofs, the store rejects: any branch with a pending `Irreversible` effect (`StoreError::HumanApprovalRequired`, invariant 4); self-approval matching `branch.agent_id` or `branch.provenance.token_id`; invalid/expired/out-of-scope/over-budget/domain-mismatched/risk-exceeding tokens; non-`Approve` verdicts; and stale or replayed `inputs_digest` values.
  - For `Human` proofs, `Irreversible` branches require a valid device signature and reversible branches reject unverified attestations.

**Rejected alternatives:**

- **Letting `"*"` worker tokens match `approve_branch`:** any existing worker could approve branches or attenuate a supervisor token.
- **Deriving `Serialize` on `ApprovalProof`:** risks persisting HMAC token signatures into state snapshots or replication deltas (violating invariant 1).
- **Skipping `inputs_digest` verification until `feat/approval-acceptance-policy`:** would allow replaying a supervisor evaluation across branches or across an auto-rebase.

## Consequences

**Positive**

- Both human device-attested approvals and bounded supervisor agent approvals pass through a single typed store gate and leave tamper-evident provenance in the VFS commit DAG.
- Worker tokens cannot escalate into approver tokens, and supervisor evaluations are cryptographically bound to the exact branch state they reviewed.

**Negative / follow-up**

- `feat/approval-acceptance-policy` remains follow-up work: the store does not yet enforce multi-signature (agent + human) acceptance rules, approval rate limits, or per-risk routing rules.
- `feat/token-lineage` remains follow-up work: self-approval checks currently compare `agent_id` and `token.id` directly, without a grant-lineage id across derived tokens.
- `feat/supervisor-approval-tools` remains follow-up work for exposing read-only branch diffs and `approve_branch`/`reject_branch` over MCP.
