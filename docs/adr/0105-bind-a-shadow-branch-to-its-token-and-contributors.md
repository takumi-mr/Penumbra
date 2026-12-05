# ADR-0105: Bind a ShadowBranch to the token that created it, and refuse approval by anyone who wrote into it

- **Status:** Accepted
- **Date:** 2026-12-05
- **Related:** AGENTS.md invariants 1 and 4, ADR-0061 (delegated approval, proposed), ADR-0081 (provenance), ADR-0086, ADR-0088 (acceptance policy), `TODO.md` `feat/token-lineage`

## Context

ADR-0088 refuses self-approval by comparing the approver with the branch's `agent_id` and creating token. But a branch recorded only its creator, and any agent that knew a branch id could add actions to it under its own token. A supervisor holding a work token and an approver token could therefore add a change to another agent's branch and then approve it, committing its own change. Such a branch's provenance also named only the creator.

`TODO.md` planned a grant-lineage id for tokens to detect self-approval across derived tokens. Attenuation already keeps the token's `id`, and a new `id` comes only from the authority issuing a new root token, so a lineage id would add nothing today and would not close the gap above.

## Decision

- **Only the creating token writes.** The store accepts an action into an existing branch only under a token whose `id` equals the branch's creating token's: that token or one attenuated from it. Others get `StoreError::NotBranchOwner`, which guests see as a capability denial. A branch with no recorded token accepts no agent action.
- **The branch records everyone who wrote.** `ShadowBranch::contributors` holds the agent id of every accepted write. An attenuated token can be bound to another subject, so the token id alone does not show who acted.
- **No contributor approves.** A human proof whose `user_id`, or an agent proof whose `agent_id` or token subject, is the creator or a contributor is refused as self-approval. The token comparison of ADR-0088 stays.
- Reading a branch's draft (`ReadOnly` actions) is not restricted here.

Rejected alternatives:

- **A grant-lineage id in the token.** No path issues two root tokens from one grant. It would change the token format and its signature for no present effect.
- **Letting any token write and recording every writer's token.** It keeps cross-agent interference, and the provenance would still name one token for changes made under several.
- **Requiring the same agent id as well as the same token.** It needs no new field, but a parent and a delegated sub-agent could no longer work on one branch, as the daemon demo and the local SLM router do.

## Consequences

**Positive**

- An agent cannot commit its own change by writing into someone else's branch, or by writing as a delegate and approving under its own name.
- An unrelated agent can no longer alter another's pending work.

**Negative**

- Agents holding separately issued tokens cannot share a branch, and a worker whose token is reissued, for example after expiry, cannot continue its old branch.
- Contributors are compared by name. One actor holding two unrelated root tokens under different subjects is not recognized; issuing them is the authority's responsibility.
- The branch's serialized view gains a field. The provenance of a commit still names only the creating token.
