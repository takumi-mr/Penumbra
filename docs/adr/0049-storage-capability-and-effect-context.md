# ADR-0049: Reach host storage only through a granted capability, passed as an effect execution context

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0028 (VFS overlay), ADR-0030 (`EffectExecutor` split from `StateDomain`), ADR-0041 (pattern: trait in the pure layer, implementation in the HAL), ADR-0047 (platform boundary; this is `refactor/vfs-storage-capability`), ADR-0048 (injected clock and entropy)

## Context

ADR-0047 lists the VFS disk I/O as a transitional exception. `penumbra_vfs::disk` called `std::fs` directly from its `Mount` and `CommitToDisk` effects. Any absolute path that passed the guard could be read or written, limited only by what the process itself could reach. This is ambient authority.

`EffectExecutor::execute_effect` is an associated function with no instance. A domain therefore had no way to receive a resource at startup, and could only reach for global ones.

On the microkernel, storage is a capability to a block device or to a file server.

## Decision

- **Effect execution context.**
  - `EffectExecutor` gains `type Context: Default + Send + Sync + 'static`.
  - `execute_effect` now takes `ctx: Arc<Self::Context>` as its first argument.
  - New `OsCoreStore::spawn_with_context(authority, node_id, queue_capacity, config, context)`. The store keeps the context and hands a clone of the `Arc` to every effect worker.
  - The existing `spawn*` functions use `Context::default()`, which must hold no resources.
  - Domains that need nothing use `type Context = ()`.
- **Storage trait in the pure layer.** `penumbra_capability::storage` defines:
  - the blocking `TreeStorage` trait: `load_tree(root, cancelled)` and `flush_tree(root, writes, deletes, cancelled)`;
  - `LoadedTree`;
  - the pure `normalize_path` and the `MAX_*` limits, moved from the VFS. The VFS re-exports them.

  An implementation must refuse roots outside what it was granted.
- **Host implementation in the HAL.** `penumbra_hal::storage::HostDirectoryStorage::new(granted)` holds one canonicalized directory.
  - A root must be absolute, and its canonical path must lie under the granted directory. This also rejects `..` and symlinked roots that point outside.
  - The previous safeguards move with the code:
    - no symlinks are followed below the root;
    - every path is validated before anything is written;
    - writes go to a temp file and are then renamed into place;
    - per-file and file-count limits.
- **VFS.**
  - `type Context = VfsContext { storage: Option<Arc<dyn TreeStorage>> }`, built with `VfsContext::with_storage(..)`.
  - Without storage, the disk effects fail with `NO_STORAGE_GRANTED`.
  - `disk.rs` and `path.rs` are removed; the VFS has no `std::fs` left.
- **CI check.** `check-core-purity.sh` now fails if `std::fs` (or `fs` in a `use std::{..}` group) appears in the `src/` of any crate other than the platform crates. Comments and tests are not checked.

Rejected alternatives:

- **Storage in `StoreConfig`.** `StoreConfig` belongs to the store and has no domain-specific type. A boxed `Any` would lose type safety.
- **Making `execute_effect` take `&self`.** That would require a domain instance. Today domains are stateless marker types, and their state lives in the store.
- **A process-global storage registry.** That is the same ambient authority again.
- **Keeping the host implementation in the VFS behind a feature.** The VFS would still depend on `std::fs`, and the boundary would rest on a build flag.

## Consequences

**Positive**

- The VFS reaches only the directories the composition root grants. Without a grant, the disk effects fail closed.
- The same context mechanism can carry other capabilities for other domains, such as network or device handles, without changing the store again.
- CI keeps host filesystem access inside the platform crates.
- New tests cover:
  - a VFS without storage, and a mount outside the grant;
  - the HAL storage directly: escapes through `..` and through a symlinked root, rejection of the whole flush on one bad path, cancellation, and invalid grants.

**Negative**

- This is a breaking change to `EffectExecutor`: every implementation adds `type Context` and the extra argument. All four existing implementations are updated.
- The default VFS context has no storage. Code that spawns a `VfsDomain` with plain `spawn` and expects disk access must now use `spawn_with_context`.
- `normalize_path` and the limits now live in `penumbra_capability`; the old paths through the VFS still work through re-exports.
- The grant is a single directory subtree. Finer-grained rights, such as read-only access or several roots, are left for later.
