# ADR-0079: Binary-safe VFS with a SHA-256 Merkle directory tree

- **Status:** Accepted
- **Date:** 2026-12-02
- **Related:** ADR-0028 (VFS overlay), ADR-0049 (storage capability), ADR-0051 (bulk state in snapshots), ADR-0058 / ADR-0077 (AST merge), ADR-0059 (native version history, proposed), ADR-0062 (Merkle diff verification), `TODO.md` `feat/vfs-merkle-tree`

## Context

ADR-0059 proposes extending the VFS into a native, content-addressed version history, staged so each piece lands independently. Previously, `penumbra_vfs` stored files only as a flat `path -> hash` map (`files`) with UTF-8-only `Text` blobs, skipped non-UTF-8 files during `TreeStorage::load_tree`, and had no content-addressed directory tree nodes.

## Decision

- **Binary-safe `Blob` replaces `Text` (`penumbra_vfs`).** Blobs store immutable `Arc<[u8]>` byte slices addressed by their SHA-256 hex digest (`blob_hash`). `content_hash(s)` remains an alias for `blob_hash(s.as_bytes())`, so text hashes are unchanged.
- **Content-addressed Merkle directory tree (`penumbra_vfs::tree`).**
  - Directories are immutable `TreeNode`s (`entries: imbl::OrdMap<String, TreeEntry>`), where each `TreeEntry` is either `Blob { hash }` or `Tree { hash }`.
  - Each `TreeNode` is hashed deterministically with SHA-256 using domain prefix `"penumbra-tree-v1\0"` over its sorted entries.
  - `VfsState` stores `root_tree: String` (serialized) and `trees: imbl::OrdMap<String, Arc<TreeNode>>` (skipped during serialization and rebuilt/verified on `ReplicaBulk::restore_bulk`).
  - Edits only rebuild nodes along the modified path; unchanged sibling subtrees retain the same SHA-256 hash and share the exact same `Arc<TreeNode>`. Deleting the last file in a directory prunes empty parent directories.
  - File-vs-directory path collisions (e.g., writing `a/b` when `a` is a file, or `a` when `a` is a directory) are rejected in `check_guard`.
- **Path-level API and merge rules preserved; binary files conflict on concurrent edits.**
  - `WriteFile` and `DeleteFile` keep their exact signatures and UTF-8 three-way merge (line + AST).
  - `WriteBinaryFile` (`vfs.write_binary_file`, base64-encoded payload) allows creating/updating arbitrary binary files. `ReadFile` returns `"content"` for UTF-8 files and `"content_base64"` + `"encoding": "base64"` for non-UTF-8 files.
  - When both sides edit a file and any of ancestor, current, or incoming content is non-UTF-8, `resolve_write_bytes` rejects the edit as a binary merge conflict instead of attempting text merge.
- **Binary-safe `TreeStorage` and `ReplicaBulk`.**
  - `LoadedTree.files` and `TreeStorage::flush_tree` (`penumbra_capability::storage`, `HostDirectoryStorage` in `penumbra_hal`) now carry `Vec<u8>` instead of `String`, loading binary files verbatim rather than skipping them.
  - `ReplicaBulk::restore_bulk` accepts arbitrary byte blobs (verifying `blob_hash`), rebuilds `trees` from `files`, and rejects snapshots whose `root_tree` does not match the rebuilt Merkle root.

Rejected alternatives:

- **Replacing `files: OrdMap<String, String>` with tree traversal on every path lookup.** Keeping `files` as a synchronized path index preserves O(log n) path lookup, diffing, and existing callers while `root_tree` / `trees` provide content-addressed directory identity and structural sharing.
- **Switching internal object hashes to BLAKE3 or Git SHA-1.** Rejected in ADR-0059: SHA-256 is already used across the workspace, avoids a new dependency, and Git export will maintain a separate mapping anyway.

## Consequences

- `VfsState` now has a canonical SHA-256 `root_tree` ready for the commit DAG in `feat/vfs-history`.
- Binary files (images, archives, Wasm binaries) can be mounted, edited, replicated, and flushed through the VFS without data loss.
- Unchanged subtrees are shared by reference (`Arc<TreeNode>`) across `ShadowBranch` forks and edits.
- ADR-0059 remains `Proposed` until the commit DAG (`feat/vfs-history`) and Git interop stages are completed.
