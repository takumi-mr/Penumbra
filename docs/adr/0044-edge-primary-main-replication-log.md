# ADR-0044: Edge-primary replication of Main as an HLC-stamped action log

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0003 (single-writer store), ADR-0004 (pure transitions), ADR-0005 (shadow branches), ADR-0016 (edge–cloud sync, Proposed), ADR-0041 (attested approvals), `architecture_docs_part3.md` §10.2, `TODO.md` `feat/quic-action-sync`

## Context

Milestone 4 links the user's device (edge) with cloud nodes. The design doc (§10.2) syncs HLC-stamped `Action` logs rather than whole states, and keeps irreversible commits anchored to the edge's hardware-attested approval. ADR-0016 requires a follow-up ADR before implementation. It leaves open who may change `Main` and what the log contains.

The store had no way to export its changes. `StoreEvent::StateCommitted` carries only the action's name, and the state and effect-result types cannot be deserialized.

This ADR covers the store side, which is network-independent. The QUIC transport (`penumbra_sync`) builds on it in a separate change.

## Decision

**Edge-primary model.**

- A store has a `StoreRole`:
  - `Primary` (the default): the edge. It changes `Main`, runs effects and approves.
  - `Replica`: a cloud mirror that only accepts the primary's log.
- A replica rejects every human or agent action, approval, rejection, challenge and effect cancellation with `StoreError::ReadOnlyReplica`. It never runs effects.
- Cloud agents will act on the edge's store through the sync link, using attenuated capability tokens issued by the edge. A compromised cloud node therefore cannot change `Main` beyond those tokens, and cannot commit irreversible effects without the edge's signed approval (ADR-0041).
- Concurrent writers and conflict resolution belong to `feat/merkle-hlc-sync`.

**The log (`ReplicationDelta`, the design's `ActionDelta`).** Every change to the primary's `Main` emits one entry containing:

- `prev_revision` and `revision`
- the primary's HLC
- a `MainChange`, which is one of:
  - `Action { origin, action }` for human or system actions applied directly
  - `BranchMerged { branch_id, approver, actions }`: the approved branch's action log plus the trigger action of its pending effect. Replaying these on `Main` reproduces the branch's draft state, because branches are always rebased onto the current `Main` (ADR-0005).
  - `EffectApplied { effect_id, result }` for effects completed on the primary
- `state_digest`: the SHA-256 of the serialized resulting state.

The digest is computed only while someone subscribes. All states use ordered containers, so identical states serialize identically.

**Applying on a replica.** `apply_replication`:

1. ignores entries the replica already has (`AlreadyApplied`)
2. rejects gaps (`ReplicationGap`)
3. replays the change with the same pure functions as the primary
4. compares digests. On mismatch it rejects the entry with `ReplicationDiverged` and leaves `Main` unchanged.
5. merges the primary's HLC into its own.

`ReplicaSnapshot` (revision, HLC, state and digest) with `reset_replica` initializes or re-synchronizes a replica. A joiner subscribes first and then takes the snapshot, so overlapping entries are skipped.

**API.**

- On `StoreHandle`: `subscribe_replication`, `replication_snapshot`, `apply_replication` and `reset_replica`.
- `StoreConfig.role` selects the role.
- Delivery uses a bounded broadcast channel (1024 entries). A subscriber that lags must re-snapshot.
- The types live in `penumbra_core::replication`. They serialize with serde. Deserializing requires `D::Action`, `D::EffectResult` and, for snapshots, `D::State` to implement `DeserializeOwned`, expressed as serde bounds instead of new `StateDomain` bounds, so existing domains are unchanged.

Rejected alternatives:

- **Ship resulting states instead of actions.** Too large, and against the design's small action log.
- **Let replicas run effects.** Effects would run twice.
- **Replicate branches.** Branches live only on the primary; cloud agents reach them through the sync link.
- **Make `D::State` and `D::EffectResult` deserializable in `StateDomain`.** That would be a breaking change for every domain and for the UI macro, and only network replication needs it.

## Consequences

**Positive**

- Pure transitions now give replication for free. Divergence (non-determinism, tampering, bugs) is detected per entry by the digest and never applied.
- Tests cover:
  - human, merged and effect changes (effects run once, on the primary)
  - write rejection on replicas
  - gaps, duplicates and forged entries
  - late joining via snapshot
  - HLC merging
  - a domain whose trigger action changes state.
- Mutation checks confirm that the tests catch a missing trigger action and a skipped digest check.

**Negative / follow-up**

- A replica that falls more than 1024 entries behind must re-snapshot. The whole state is serialized for each snapshot and for each digest while subscribed. That is fine for current domains, but large domains will need Merkle hashes (`feat/merkle-hlc-sync`).
- Fields skipped by serialization are not covered by the digest or the snapshot. For the VFS, that means blob contents, which must travel as bulk data.
- The network transport, peer authentication and agent forwarding are the next change (`penumbra_sync`).
