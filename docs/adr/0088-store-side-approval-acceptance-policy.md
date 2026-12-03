# ADR-0088: A store-side acceptance policy for branch approvals

- **Status:** Accepted
- **Date:** 2026-12-04
- **Related:** AGENTS.md invariant 4 (human-in-the-loop), ADR-0041 (attested approvals), ADR-0061 (delegated approval to supervisor agents, proposed), ADR-0086 (typed approval proofs), `penumbra_core::risk::RiskPolicy`, `TODO.md` `feat/approval-acceptance-policy`

## Context

ADR-0086 made `ApproveBranch` carry a typed proof, but the store accepted any valid agent proof for any reversible branch. ADR-0061 §1 asks for more: the store decides, from the branch's risk and side-effect level, whether an agent alone, an agent and then a human, or only a human may approve. It must reject self-approval and cap how much one approver can approve. Routing (who is asked) stays advisory. Acceptance has to be in the store, pure, and the same on every replica.

## Decision

- **`AcceptancePolicy` in `penumbra_core::approval`**, next to `RiskPolicy`. `requirement(risk_score, irreversible)` returns one of:
  - `AgentOnly`: a supervisor agent's approval suffices. A human may also approve.
  - `AgentThenHuman`: the agent approves first, then a human. A human alone does not suffice.
  - `HumanOnly`: agent proofs are refused with `HumanApprovalRequired`.
  - A branch holding an `Irreversible` effect is always `HumanOnly`, whatever the thresholds say (invariant 4). The risk score is the branch's effective score, the same one the token's `MaxRiskScore` caveat is checked against.
  - Two thresholds pick the tier: `agent_only_max_risk` and `agent_then_human_max_risk`. If they are misordered, the stricter tier wins.
  - **The default allows an agent alone for every reversible branch**, with no caps. That is the behaviour of ADR-0086, so existing deployments do not change until they set a policy through `StoreConfig::acceptance_policy`.
- **Agent then human.**
  - The agent's proof is verified in full (token, caveats, verdict, `inputs_digest`). The store records it as a pending co-approval and returns the new `DispatchOutcome::ApprovalRecorded { awaiting: Human }`. Nothing commits.
  - A human proof first checks that a co-approval exists (else `AgentApprovalRequired`) and that its `inputs_digest` still equals the branch's current `evaluation_digest()`. If the worker added an action or an auto-rebase changed the base, the agent's review is stale and the human is refused. A second agent proof for the same state is refused too.
  - The human and the agent must be different principals.
  - On commit, both approval records go into the provenance in the order given. The commit's approver label is the human.
  - A pending co-approval is dropped with its branch (approved, rejected, or discarded on a rebase conflict).
- **Self-approval.** A principal cannot approve a branch of its own agent:
  - a human proof whose `user_id` is the branch's `agent_id`;
  - an agent proof whose `agent_id` or token subject is the branch's `agent_id`;
  - an agent proof whose token is the branch's token.
- **Limits.** `ApprovalLimits { max_per_token, max_per_window, window_ms }` caps the approvals one approver token may give, in total and per time window (the store's injected clock). A breach returns `ApprovalLimitExceeded` and counts nothing. An accepted agent approval counts, including the first half of a pair. Humans are not capped.
- **Order of checks for an agent proof:** the requirement, self-approval, the token's capability caveats, then the limits, the verdict and the digest. A caller without a valid token learns nothing about the limits.

Rejected alternatives:

- **Letting a human approve first, then the agent.** The agent's review is the cheap, repeatable step. Putting it first means a human is only asked about branches the agent has accepted, and the order in the provenance matches the order of the decisions.
- **A multi-signature that accepts both approvals in any order and as a batch.** It needs a store of partial approvals with no clear owner. The fixed order keeps one slot per branch.
- **Counting approvals in the token's effect budget only.** That budget is shared with other actions and set by the grant, not by the store's policy.

## Consequences

**Positive**

- A deployment can require a human for medium-risk branches and for anything risky, while letting an agent clear the low-risk ones, with one pure rule that replicas agree on.
- A stale agent review cannot be reused to commit changed work.
- A compromised supervisor token is bounded by a count and a rate, not only by its caveats.

**Negative / follow-up**

- Pending co-approvals and the usage counters live in the primary's memory. They are not replicated or persisted, so a restart of the primary drops them: the agent must approve again, and the limits start from zero.
- Self-approval across derived tokens still compares the token's own id and subject. A grant-lineage id is `feat/token-lineage`.
- `ApprovalRecorded` is a new `DispatchOutcome` variant. Clients that match every variant need an arm for it. The console and shell are not changed here, and `feat/supervisor-approval-tools` will expose it.
- Standing mandates (an agent's approval counting as a human's) remain an owner decision (ADR-0061).
