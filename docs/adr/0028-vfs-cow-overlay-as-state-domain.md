# ADR-0028: VFS copy-on-write overlay as a `StateDomain` with three-way merge on rebase

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** `crates/os_core_runtime/src/vfs/`, `tests/vfs_pure.rs`, `tests/vfs_runtime.rs`, `architecture_docs_part1.md` §3 (Layer 2) and §4.2, ADR-0002, ADR-0004, ADR-0005, ADR-0013

## Context

Agents need to edit files. Their edits must be isolated and previewable, they must merge with concurrent human edits, and they must reach the host disk only with human approval. The design documents call for an in-memory copy-on-write VFS overlay with AST-level semantic merging. AST merging (Tree-sitter) requires C runtime and grammar code, which cannot run under Miri and needs a C toolchain in CI.

## Decision

- Model the VFS as a regular `StateDomain` (`VfsDomain`), not as a separate subsystem. The existing runtime then provides `ShadowBranch` isolation, O(1) forks, zero-cost rejection, auto-rebase and the approval gate without new machinery.
- State consists of four parts, all `imbl` maps:
  - `files`: path → content hash.
  - `blobs`: content hash → text, content-addressed. Blobs are not serialized into MCP snapshots; contents are read through `vfs.read_file`.
  - `persisted`: path → hash, as last synced with disk.
  - `mount_root`: the mounted host directory.
- `vfs.write_file` carries `base_hash`, the hash of the content the agent edited. If the current content differs, the domain three-way merges, using `blobs[base_hash]` as the common ancestor, both in the guard and in the transition. Both stay pure. During auto-rebase this merges concurrent human edits. Overlapping edits fail the guard and discard the branch (`BranchConflicted`).
- Merging goes through a pluggable `SemanticMerger` trait. This PR ships only a line-based merger built on **`diffy` 0.4** (pure Rust, no `unsafe`). **Tree-sitter AST merging is deferred** to a follow-up PR with its own ADR.
- Disk I/O is confined to effects:
  - `vfs.mount` loads files from disk and `vfs.commit_to_disk` writes them back. Both are `Irreversible`, so agent requests freeze for human approval.
  - The mount root must be absolute and is canonicalized.
  - Relative paths reject absolute paths, `..`, drive prefixes and control characters.
  - Symlinks under the root are never followed. On load they are skipped; on flush they cause rejection.
  - Writes go to a temp file and are renamed into place.
  - Files are limited to 1 MiB each and 4096 per mount. Only UTF-8 text is loaded.
- UI enablement and MCP exposure for VFS tools come from `define_dual_actions!` (Dual Projection invariant). Action-specific checks (path validity, base hash, mergeability) extend `check_guard`.

Alternatives rejected:
- A separate VFS subsystem with its own transactions: duplicates ShadowBranch, rebase and approval.
- Tree-sitter in this PR: adds a C toolchain and Miri-incompatible code before the overlay itself is proven.
- Overwrite-on-rebase (last writer wins): silently discards human edits.

## Consequences

- File edits by agents get the same guarantees as other domain actions: isolation, merge-or-conflict on rebase, and approval before external effects.
- `blobs` is append-only within a session, so that old bases stay resolvable. Memory grows with edit history, and garbage collection of unreachable blobs is a follow-up.
- Line-based merging conflicts on edits within the same lines that an AST merger could reconcile. This is addressed by the deferred Tree-sitter `SemanticMerger`.
- Mount replaces the in-memory file set, so its guard requires no unsaved changes.
- The check against symlinks has a time-of-check/time-of-use window between path validation and the write. This is acceptable while the host OS is the trust boundary (before Milestone 3's `Landlock`/`seccomp` lockdown).
