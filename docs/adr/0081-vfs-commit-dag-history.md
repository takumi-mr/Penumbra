# ADR-0081: Retained commit DAG for Main, as VFS-native history

- **Status:** Accepted
- **Date:** 2026-12-02
- **Related:** ADR-0059 (native version history, proposed), ADR-0079 (binary-safe VFS Merkle tree), ADR-0028 (VFS overlay), ADR-0044 (replication log), ADR-0062 (Merkle diff verification and HLC conflict resolution), `TODO.md` `feat/vfs-history`

## Context

ADR-0059 stages a native, content-addressed version history for `Main`. Stage 1 (`feat/vfs-merkle-tree`, ADR-0079) made the VFS a binary-safe Merkle directory tree whose identity is the `root_tree` SHA-256 hash. This stage (`feat/vfs-history`) adds the retained commit DAG: every commit records its parents, the root tree hash, the HLC stamp, its origin, the approver, and provenance digests.

Two facts shape the design:

- **Commit metadata is store-level, not domain-level.** A commit needs the HLC stamp, the origin (human or which agent), the approver, and provenance (capability token id, subject, caveat digest, approval-signature digest). Only the single-writer store has these; a pure `VfsDomain::transition` does not.
- **History must survive the VFS's own GC and replication.** `VfsState` skips `blobs` and `trees` during serialization and rebuilds them from `files` on snapshot restore. A commit references a *historical* `root_tree` whose tree nodes and blobs are no longer reachable from the current `files`, so a rebuild-from-`files`-only restore would drop history.

## Decision

We will keep the commit DAG **inside `VfsState`** (VFS-native), and let the store supply only the metadata through a defaulted `StateDomain::SUPPORTS_HISTORY` flag and three defaulted `StateDomain` methods.

### Commit metadata from the core (`penumbra_core::history`)

- `CommitOrigin::{Human{user_id}, Agent{agent_id}, System}`.
- `Provenance { agent_id: Option<String>, token_id: Option<Uuid>, subject: Option<String>, scope_digest: Option<[u8;32]>, approver: Option<String>, approval_signature_digest: Option<[u8;32]> }`. Token secrets and HMAC signatures are never stored (invariant 1); the token scope (allowed actions, resource prefix, side-effect ceiling, budget, expiry, caveats) and the ECDSA approval signature are not secrets, so only their SHA-256 digests are recorded (`scope_digest`).
- `CommitMeta { hlc, origin, approver, provenance, message }` — the store hands this to the domain.

### Domain hooks (`StateDomain`, defaulted no-ops)

- `const SUPPORTS_HISTORY: bool = false` — the store seals commits, emits `Commit`/`Restore` log entries and accepts `commit_history`/`restore_history` only when this is `true`. Domains without history keep their revision numbering and replication log unchanged, and a history operation on them fails with `StoreError::HistoryError`.

- `seal_commit(state, &CommitMeta) -> State` — append a commit of the current working state; default returns `state` unchanged (domains without history are unaffected).
- `restore_commit(state, target_id: &str, &CommitMeta) -> Result<State, String>` — restore a past commit as a *new* commit; default errors.
- `has_uncommitted_changes(state) -> bool` — whether the working state differs from the history head; default `false`.

### VFS-native commit DAG (`penumbra_vfs::history`)

- `CommitId([u8;32])` (hex), `Commit { id, parents: Vec<CommitId>, root_tree: String, hlc, origin, approver, provenance, message }`, and `CommitDag { commits: imbl::OrdMap<CommitId, Arc<Commit>>, head: Option<CommitId> }`.
- The commit id is the SHA-256 of the canonical serialization of `(parents, root_tree, hlc, origin, approver, provenance, message)`. Parents are normally `[head]`; the model admits two parents for a merge, but Main is single-writer so history is linear today.
- `VfsState` gains `history: CommitDag`, serialized. The `trees` map loses its `#[serde(skip)]` so historical trees survive replication; only `blobs` (content) stay out of the serialized form and travel via `ReplicaBulk` as before. Writes no longer prune `trees` to the current root (that would drop the nodes history points at); unreachable nodes are collected by the history-aware `gc_blobs`, like blobs. `serde` is built with its `rc` feature in `penumbra_vfs` to serialize the `Arc`-shared nodes and commits.

### When commits are made

- **Agent edits stay uncommitted** in a `ShadowBranch`, as before.
- **Approval seals a commit.** `ApproveBranch` merges the branch into Main and then calls `seal_commit` with `origin = Agent{agent_id}`, `approver`, and provenance captured when the branch was created, plus the approval-signature digest when the branch carried an irreversible effect.
- **Human direct edits accumulate as working state.** A human `WriteFile`/`DeleteFile` changes Main but does not seal a commit. An explicit commit operation (`StoreHandle::commit_history`) seals the working state with `origin = Human{user_id}`.
- **Effect results that change the tree seal a commit.** After an effect result is applied, the store seals a `System` commit when the domain supports history and `has_uncommitted_changes()` is true (e.g. a `Mount` whose `Loaded` result replaces the file set). `Flushed` only updates `persisted` bookkeeping and does not change `root_tree`, so it does not commit.
- **Rewind restores, never rewrites.** `StoreHandle::restore_history(target)` finds the target commit's `root_tree`, rebuilds the working `files` from the retained tree, and seals a new commit whose parent is the current head. History stays append-only; external effects already performed are not undone (ADR-0059 §2).

### Replication, GC, compaction

- Commits replicate because they are part of `VfsState`, so `ReplicaSnapshot` carries them and the state digest and Merkle root cover them. The store also emits `MainChange::Commit { meta }` and `MainChange::Restore { target_id, meta }` so an in-sync replica replays `seal_commit`/`restore_commit` deterministically from the log without a full snapshot.
- `ReplicaBulk::restore_bulk` verifies that every blob's key matches its content, that `files`/`persisted` and every commit-reachable tree's blobs are present, and that `trees` contains the current and every historical `root_tree`.
- VFS blob/tree GC becomes history-aware: reachability is computed over the working tree *and* every commit's `root_tree`. A `GcHistory` action drops commits that are unreachable from `head`, and `VfsState::compact_history(keep)` trims the oldest commits from the head chain (retaining their trees/blobs only while still reachable). Compaction bounds memory at the cost of losing restore targets beyond the window.
- HLC conflict resolution and Merkle diff verification (ADR-0062) are unchanged: commits carry the HLC the store already maintains, and VFS `merkle_leaves` now includes a leaf per commit and per tree node so tampering with history is caught by the Merkle root.

Rejected alternatives:

- **A generic, store-owned commit DAG with `history_root`/`restore_history_root` domain hooks.** The store would hold `CommitId -> root` but could not make the VFS's blob/tree GC history-aware, because the domain's `gc_blobs` (called after `Mount` effects) cannot see a store-side DAG. Keeping the DAG in `VfsState` keeps GC, Merkle leaves, and restore in one place.
- **Sealing every human action as a commit.** Rejected in ADR-0059: it is too fine-grained. Working-state-plus-explicit-commit matches how people use Git.
- **Rewinding by moving Main to an old root.** History rewrite, rejected in ADR-0059.

## Consequences

**Positive**

- Agents never drive Git; the OS branches, merges, commits on approval, records provenance, and restores append-only.
- Every commit records who authorized it, under which capability, and who approved it, which a Git log cannot.
- History, GC, Merkle coverage, and replication share the VFS domain, so a tampered or truncated history is caught by the same snapshot verification as blobs.

**Negative / follow-up**

- The persisted/replicated `VfsState` format changes again (`trees` becomes serialized, `history` is added). This needs a format version/migration when on-disk persistence lands.
- Human-edit commit granularity (explicit commit vs approval) is a working model that needs validation with real use.
- Compaction trades restore reachability for memory; the retention policy is a knob, not a solved problem.
- History covers the VFS domain only; other domains adopt it later (ADR-0059 §2), and cross-domain rewinds wait on `feat/multi-domain-saga`.
- Git export/import (ADR-0059 §3) remains follow-up work.
