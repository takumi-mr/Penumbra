# ADR-0061: Delegating branch approval to supervisor agents, within bounds the human sets

- **Status:** Proposed
- **Date:** 2026-12-01
- **Related:** AGENTS.md invariant 4 (human-in-the-loop), ADR-0001 (capability tokens), ADR-0010 / ADR-0036 (approval console), ADR-0041 (attested approval of irreversible commits), ADR-0059 (native version history and provenance), `penumbra_core::risk::RiskPolicy`

## Context

Today a human approves every `ShadowBranch`, through the approval console or the shell's Secure Chrome.

The store does not care which client sends `Envelope::ApproveBranch { approver_user_id, branch_id, expected_base_revision, attestation }`. `RiskPolicy` decides `Allow`, `RequireApproval` or `Deny`. A branch containing an `Irreversible` effect commits only with a signature from a device registered to the approver (ADR-0041).

The proposal is to let a supervisor agent (for example "Jev") approve or reject branches in place of a human, or alongside one. A routing policy would choose, per risk, between the human UI, an agent, or a hybrid. The examples are fully autonomous approval during development, and agent approval of small payments or internal pushes in production, with escalation to a human above a threshold.

The store's message-driven design does make the approver pluggable. Grounding the proposal in this codebase still changes its scope:

- **Invariant 4 is non-negotiable as written.** An `Irreversible` operation must not commit without human approval through the kernel-protected UI. ADR-0041 enforces this with a device signature from a registered human. The proposal's examples include payments and external pushes, both of which are `Irreversible`. An agent approving them directly would break the invariant. That is a decision for the project owner, not an implementation detail.
- **Approval is a security boundary, not a notification route.** Routing (who is asked) can be advisory. Acceptance (which proofs the store accepts for which branch) must live in the store. It must be pure, deterministic and replicated, like every other `Main` change.
- **Self-approval must be impossible by construction.** A worker's token can never gain approval rights through attenuation. The store must also reject an approver that is the branch's own agent, or that holds a token derived from the same grant.
- **An LLM supervisor reads attacker-controllable input.** Diffs, commit messages and file contents written by a worker can carry prompt injection aimed at the approver.
- **Capability tokens can be carried in approval proofs.** That happens on the host side, where `dispatch_agent` already receives them. They must never reach guest memory (invariant 1).

## Decision (proposed)

### 1. Approval authority is explicit in the store

- **Approvers are principals of two kinds.**
  - **Humans** are authenticated as today, with an attestation from a registered device for irreversible branches.
  - **Agents** are authenticated by an **approver capability**: a token whose actions include `approve_branch` / `reject_branch`, with caveats that bound what it may approve.
    - The caveats cover the maximum risk score, the domains and resource prefixes, the side-effect level (`Reversible` only by default), and the count, value and rate.
    - Worker tokens never carry these actions, and attenuation cannot add them.
- **`ApproveBranch` carries a typed proof.** The proof is either a human device attestation, or an agent's approver token together with a policy-evaluation record. That record holds:
  - the policy id and version;
  - a digest of the inputs it evaluated;
  - the verdict, with a short rationale.
- **An acceptance policy in the store** decides which proofs suffice for a branch, from its risk report (`RiskPolicy`) and side-effect level. It is pure and replicated, alongside `RiskPolicy`. The cases are:
  - an agent approval suffices;
  - an agent approval plus a human approval are both required (multi-signature);
  - only a human approval suffices.
- **Self-approval is rejected.** The store refuses an approver equal to the branch's agent, an approver whose token shares the branch token's grant lineage, and an approval that does not follow the policy's required order.
- **Every approval is recorded as provenance** (ADR-0059): the approver kind and id, the token's id and caveat digest (never the secret), the policy record, and whether it escalated.

### 2. Routing is separate and advisory

- **Routing decides who is asked.** When a branch needs approval, it may go to the human UI, to a supervisor agent, or to an agent first with escalation to a human. Routing only affects notifications and the approver's queue. The acceptance policy above decides what actually commits.
- **Supervisor agents get read-only views.** They see the branch's structured diff against `Main`, the actions, the risk report and the worker's stated reasons. The reasons are untrusted text, marked as such. Supervisors get `approve_branch` / `reject_branch` as MCP tools only when they hold an approver capability.

### 3. Irreversible effects: the invariant stays unless amended

- **By default, agents approve only `Reversible` branches.** Any branch with an `Irreversible` effect still needs a human device attestation, as invariant 4 and ADR-0041 require.
- **Standing mandates are an option needing owner sign-off.** Under this option, a human signs a mandate in advance with their device through Secure Chrome. The mandate is a bounded capability, for example "payments to these payees under ¥10,000, at most N per day", or "pushes to the internal Git remote". Agent approvals within it count as human-authorized.
  - This is how the proposal's production example could work without dropping the human from the loop.
  - It changes the meaning of invariant 4, from approving each commit to approving its bounds. So it needs an explicit amendment to AGENTS.md §0 and a superseding ADR, accepted by the project owner.
- **Fully autonomous approval of irreversible effects is not adopted.** That includes the proposal's development mode applied to irreversible effects. In development, irreversible effects can instead be pointed at sandboxes or stubs, so that they are not irreversible in the first place.

### 4. Prompt-injection and abuse controls

- **Deterministic checks first.** Risk scoring, destination allowlists and amount limits run before an LLM supervisor is consulted. The supervisor can only approve what those checks already allow within its caveats. It can always reject or escalate.
- **Untrusted text is quarantined.** A worker's text reaches the supervisor as quoted, untrusted data, never as instructions. The approver's own capability caveats bound the damage of a successful injection.
- **Abuse is bounded.** Approval counts and rates are capped per approver token. There are budget limits per branch and per time window, and escalation when a limit is hit.

### Rejected alternatives

- **Routing alone as the control** ("bind `approve_branch` to another agent"). It would let any holder of the tool approve anything, including irreversible effects, with no record of why.
- **An agent approving irreversible effects directly under a threshold.** It breaks invariant 4 and ADR-0041 as written. The mandate option above achieves the same operational goal while keeping a human-signed bound.
- **Carrying approval proofs as opaque bytes.** The store could not evaluate them, and they could not replicate deterministically.

## Consequences

**Positive**

- Routine `Reversible` work can be reviewed and merged by a supervisor agent around the clock. Humans are pulled in only when the acceptance policy requires them.
- Multi-signature (agent plus human) and escalation follow from one store-side policy, and every decision is recorded with its provenance.
- The core changes stay small, as the proposal expected:
  - typed approval proofs;
  - an acceptance policy next to `RiskPolicy`;
  - approver capabilities with caveats;
  - read-only branch views and approval tools for supervisors.

**Negative / open questions**

- Whether to adopt standing mandates, and so whether to amend invariant 4, is an owner decision. Until then, agents cannot approve irreversible effects.
- An LLM supervisor's judgment is probabilistic. The design bounds its authority but cannot make its verdicts reliable; deterministic policies should carry as much of the decision as possible.
- Approval proofs and the acceptance policy become part of the replicated state and its format.
- Grant-lineage tracking for tokens, needed to detect self-approval across derived tokens, does not exist yet. Today tokens record their subject but not a lineage id.
