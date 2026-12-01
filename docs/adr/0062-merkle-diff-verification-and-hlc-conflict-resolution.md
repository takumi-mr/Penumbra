# ADR-0062: Merkle diff verification of persistent state and HLC-based conflict resolution

- **Status:** Accepted
- **Date:** 2026-12-02
- **Related:** ADR-0044 (edge-primary replication log), ADR-0045 (QUIC state sync), ADR-0051 (bulk state in snapshots), ADR-0052 (keep-alive and reconnection), `TODO.md` `feat/merkle-hlc-sync`

## Context

ADR-0044 made Main replicate as an HLC-stamped action log and left two gaps to this task:

1. **Verification is whole-state.** The per-entry digest and the resync snapshot serialize the entire state. Fields skipped by serialization — the VFS blob contents — are not covered at all, so a corrupted or tampered snapshot that carries a wrong blob passes the digest check. A replica that falls more than 1024 entries behind must re-snapshot, transferring the whole state again.
2. **No conflict resolution.** The design doc (§10.2) assumes the cloud may queue agent actions while the link is down; on reconnect those actions race against local human edits made in the meantime. ADR-0044 explicitly deferred concurrent writers and conflict resolution here.

## Decision

**Merkle projection of every domain state.**

- `StateDomain` gains `merkle_leaves(&State) -> Vec<MerkleLeaf>` with a default that hashes the whole serialized state into one leaf (the same coverage as the digest).
- `penumbra_core::merkle` builds a `MerkleIndex`: leaves sorted by a domain-chosen stable key, a SHA-256 binary root, a per-leaf inclusion proof, and `diff(&self, other)` listing only the changed and removed leaves.
- The VFS overrides `merkle_leaves` with per-path, per-persisted-hash and per-blob leaves, so the root covers blob contents that serialization skips. A snapshot whose blob was tampered with now fails the root check even though its digest is unchanged.
- `ReplicaSnapshot` carries `merkle_root`; `reset_replica` recomputes and verifies it next to the digest.
- `StoreHandle::merkle_index()` exposes the current index so the sync layer can diff a replica's index against the primary's, request only the diverging leaves and verify each against the primary's root with a proof — no full re-hash of either side.
- The store keeps a bounded replication backlog (1024 entries) regardless of subscribers. `StoreHandle::replication_backlog_since(after)` returns the contiguous run of deltas after a revision, letting a lagged replica catch up incrementally instead of re-snapshotting. When the base revision is outside the backlog, the caller falls back to the snapshot. This narrows the ADR-0052 rejection of "resuming from the last applied revision": a negotiation step is still unnecessary while the primary can just hand over its backlog.

**HLC conflict resolution as a pure decision, execution through the normal path.**

- `penumbra_core::conflict::resolve_concurrent(local, remote)` is pure and deterministic:
  1. remote `Irreversible` actions are never auto-applied; they are escalated for human approval (invariant 4), even when they would lose a race;
  2. a remote action on a resource whose local counterpart (since the common ancestor) has a strictly later HLC is superseded — recorded, not applied;
  3. remote actions on the same resource keep only the latest by the total order (physical, logical, node id);
  4. the rest are admitted in HLC total order.
- `StoreHandle::merge_remote_actions(remote, base_revision)` takes the local side from the backlog since `base_revision`, runs the resolver, and dispatches each admitted action through the ordinary `handle_dispatch` path, so guards, capability checks and the VFS three-way rebase all still apply. The HLC of every remote action (admitted, superseded or escalated) is merged into the store's clock first, preserving causality.
- The result `MergeReport` returns applied outcomes, superseded conflicts and escalated actions; escalated ones are for the human approval UI, which the (still open) cloud-MCP entry will surface.

Rejected alternatives:

- **Merge the divergent states directly (state-based merge) and commit the result.** The replication log is an action log; a merged state cannot be expressed as a replayable `MainChange`, so a replica could not follow. Deciding, then re-executing through the normal path keeps one code path and one log.
- **Per-delta Merkle roots.** Building the index re-hashes the whole state (per-domain leaves are not yet incrementally cached), which is too heavy per commit. Roots are computed at snapshot time and on demand; per-commit coverage keeps the digest.
- **Vector clocks.** HLC already gives a total order that is enough for LWW on resources, at a fraction of the log size.

## Consequences

**Positive**

- Blob contents are now covered by snapshot verification; a tampered VFS snapshot is rejected by the Merkle root while its digest stays valid (tested).
- Divergence is localizable: the index diff names exactly which leaves changed, and inclusion proofs let a replica verify single leaves without the full state.
- A lagged replica can catch up from the backlog instead of a full snapshot (tested with no subscribers connected, since the backlog now records unconditionally).
- Conflict resolution is a pure, Miri-tested function; irreversible remote actions can never slip through it.

**Negative / follow-up**

- `merkle_index()` is O(state) per call and not yet incremental; caching and structural diffing over the `imbl` trees belong to `feat/vfs-merkle-tree` (ADR-0059).
- The transport does not yet speak the catch-up protocol: `penumbra_sync` still resyncs via snapshot only. Wiring `replication_backlog_since` and the leaf-diff exchange into the session is follow-up work.
- Remote actions applied as `Origin::Human`-carrying envelopes bypass capability re-validation; the cloud-MCP entry must wrap them in attenuated tokens so they dispatch as `Origin::Agent`.
- Backlog memory: 1024 deltas of full actions is bounded but real; VFS branch merges can carry long action lists.
