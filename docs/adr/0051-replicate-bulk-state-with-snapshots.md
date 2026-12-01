# ADR-0051: Carry the state that serde leaves out alongside replication snapshots (VFS blobs)

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0028 (VFS overlay), ADR-0044 (edge-primary replication log), ADR-0045 (QUIC state sync)

## Context

ADR-0044 and ADR-0045 leave the VFS out of network replication:

- `VfsState` did not implement `Deserialize`, so a replica could not decode a snapshot.
- `VfsState::blobs` (file contents by content hash) is `#[serde(skip)]`. The serialized state feeds the MCP read view and the replication digest, and putting every file's contents into those is too costly. As a result, a snapshot carried paths and hashes but no contents.

The replication log is not affected. A delta replays the action, which carries the content, or the effect result, which carries the loaded files. So only snapshots lose data: the initial sync, a resync, and the snapshot sent when the replication subscriber lags.

## Decision

- **Domain contract.** `penumbra_core::replication::ReplicaBulk: StateDomain` has two methods:
  - `bulk_entries(&State) -> Vec<BulkEntry>`: the data to send next to a snapshot.
  - `restore_bulk(State, Vec<BulkEntry>) -> Result<State, String>`: rebuilds and verifies the full state on the replica.

  `BulkEntry { key, data }` is a domain-defined key with opaque bytes. The defaults send nothing and reject any entries, so a domain whose serialized state is already complete only needs `impl ReplicaBulk for D {}` (as `WorkspaceDomain` does).
- **VFS.**
  - `VfsState` now derives `Deserialize`. `blobs` stays skipped and comes back empty.
  - `bulk_entries` sends every blob as `(content hash, UTF-8 bytes)`.
  - `restore_bulk` checks each entry:
    - the content must be UTF-8;
    - its SHA-256 must equal its key;
    - every hash that `files` or `persisted` refers to must be present.

    Any failure rejects the whole snapshot. The replication digest still excludes blobs, so the content hashes are what protect them.
- **Wire format (`penumbra_sync`, protocol version 2).**
  - A snapshot transfer now carries `SnapshotPayload { snapshot_json, repeated BulkEntry entries }`, Protobuf-encoded. It is split into `SnapshotChunk`s as before, and the SHA-256 on the last chunk covers the whole payload.
  - The edge builds the payload from `bulk_entries`. The cloud decodes it and calls `restore_bulk` before `reset_replica`. A rejected snapshot is logged and not applied.
  - `EdgeSync::connect`, `CloudListener::accept` and the internal tasks now require `D: ReplicaBulk` instead of `D: StateDomain`.

Rejected alternatives:

- **Serializing blobs in `VfsState`.** Every MCP read and every replication digest would then serialize all file contents.
- **Sending blobs as separate bulk frames with their own transfer protocol.** Snapshots are already chunked and checksummed. One more field in the payload keeps a snapshot atomic: the replica never sees a state without its blobs.
- **A second, "replication" serde representation of the state.** That needs per-domain serializer plumbing or wrapper types. The bulk entries keep the existing JSON and add only what is missing.
- **Fetching missing blobs on demand from the edge.** This adds a request/response protocol and a window in which the replica has files without contents.

## Consequences

**Positive**

- The VFS replicates over QUIC. A loopback test covers:
  - contents loaded from disk (an effect) and written before connecting, which arrive in the snapshot;
  - writes and a disk flush after connecting, which arrive through the log;
  - a resync.
- Pure tests cover the restore round trip and its rejections, and they also run under Miri. Rejection cases: a tampered blob, a missing blob, a non-UTF-8 blob, and the default contract refusing entries.
- Mutation check: a VFS that sends no blobs makes the end-to-end test fail, because the snapshot is rejected and the replica never syncs.

**Negative**

- The protocol version changes from 1 to 2. Edges and clouds must be upgraded together; the `Hello` check refuses mismatched versions.
- Snapshots copy every blob, including blobs no file references until `vfs.gc_blobs` runs. The total stays under the existing 256 MiB snapshot limit. Larger workspaces need content-addressed incremental transfer, which is part of `feat/merkle-hlc-sync`.
- Blob contents are still outside the replication digest. A replica that replays a corrupted log entry is caught only through the hashes it references.
