# ADR-0089: A hash-chained ledger of branch approvals and rejections

- **Status:** Accepted
- **Date:** 2026-12-04
- **Related:** ADR-0081 (VFS commit DAG history), ADR-0082 (Git export and import, §5), ADR-0086 (typed approval proofs), ADR-0088 (approval acceptance policy), ADR-0061 (delegated approval), `TODO.md` `feat/approval-ledger`

## Context

ADR-0081 made every approval seal a commit carrying the approval's provenance. ADR-0082 §5 then made a seal with an unchanged tree a no-op, because an empty commit would move the history head and break Git fetch. Since then, an approval that changes no tree leaves no durable record of who approved it or with which proof. Examples are a Git push, the approval of a fetch, and a mount. These are `Irreversible` actions with external effects, the ones an audit needs most. Rejections were never recorded at all. The only traces were the replication backlog and store events, which are bounded and in memory.

## Decision

- **A decision ledger in `penumbra_core::ledger`**, separate from the commit DAG.
  - `DecisionEntry { hlc, branch_id, agent_id, branch_digest, decision }`, where `decision` is one of:
    - `Approved { approvals, effect_id, commit }`: `approvals` are the accepted `ApprovalRecord`s in order; `commit` is the commit the approval sealed, or `None` when the tree did not change.
    - `Rejected { rejected_by }`.
  - `branch_digest` is `ShadowBranch::evaluation_digest()` at the moment of the decision. A supervisor's `inputs_digest` equals it, so the entry names exactly the reviewed state.
  - `DecisionLedger` is append-only and hash-chained. A record's id is SHA-256 over a domain prefix, the previous record's id and the entry's JSON form. `verify()` detects a removed, reordered or altered record. Only non-secret data is stored (invariant 1).
- **Every approval and every rejection appends one entry.** Commit sealing does not change: it still happens only when the tree changed (ADR-0082 §5 stands). A two-step approval (ADR-0088) is one entry, written when the human completes it. The agent's half alone records nothing, because nothing has been decided yet.
- **Store and domain.** Two defaulted hooks are added to `StateDomain`, both no-ops by default:
  - `record_decision(state, &DecisionEntry)`
  - `history_head(state)`, which the store compares before and after the seal to fill `commit`.
  The store emits `MainChange::Decision { entry }`, and a replica replays it with `record_decision`. The digest check applies as for any other change.
- **VFS only.** `VfsState` holds the ledger (`#[serde(default)]`, so older snapshots load with an empty one). It is part of the state digest and of the Merkle leaves (`vfs:ledger:head`, `vfs:ledger:<id>`). A forged ledger in a snapshot is therefore refused like forged history. Domains without history (`SUPPORTS_HISTORY = false`) record nothing, as before.
- **Not exported to Git.** Git cannot carry it. The commit trailers of ADR-0082 remain the only provenance in Git.

Rejected alternatives:

- **Sealing an empty commit for every approval again.** It brings back the head move that ADR-0082 §5 removed, and pushes empty commits to Git.
- **Carrying unrecorded approvals into the next commit's provenance.** The record would appear at an unpredictable later time, or never.
- **A store-level ledger for every domain.** The store keeps no durable state of its own today. Domains that persist and replicate their state are the natural home. A shared ledger can follow once the store has persistence.

## Consequences

**Positive**

- Every approval and rejection on the VFS is durable and replicated, and it is tamper-evident both on its own (`verify`) and through the Merkle root. That includes the supervisor's and the human's proofs, and the effect each approval started.

**Negative / follow-up**

- **Effect outcomes are not recorded.** The ledger says an approval started effect `X`, not whether `X` succeeded. A later `EffectSettled { effect_id, outcome }` entry would close that gap. It is listed in `TODO.md`.
- Domains without history, such as the demo workspace, still keep no record of decisions.
- The ledger grows without bound, like the commit DAG. There is no read tool for it yet (MCP or console). A view belongs with `feat/supervisor-approval-tools`.
- Branches discarded by an auto-rebase conflict are not decisions and are not recorded. The `BranchConflicted` event remains their only trace.
- The record id hashes the entry's JSON form. Changing these types changes future ids, so a change of format needs a new hash prefix version.
