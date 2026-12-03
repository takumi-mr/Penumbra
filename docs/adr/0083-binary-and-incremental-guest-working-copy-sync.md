# ADR-0083: Binary files and incremental sync for guest working copies

- **Status:** Accepted
- **Date:** 2026-12-03
- **Related:** ADR-0068 (working-copy sync for microVM guests), ADR-0079 (binary-safe VFS), ADR-0066 (guest ABI), `TODO.md` `feat/microvm-vfs`

## Context

ADR-0068 syncs a guest's working copy through the guest ABI, but only for UTF-8 text: its `LocalTree` deals in strings, and binary files are not synced. Since ADR-0079 the VFS stores bytes, and `vfs.read_file` returns non-UTF-8 content as base64 and `vfs.write_binary_file` accepts it. The baseline of ADR-0068 also keeps a copy of every file's content in memory, and the only way to see the host's changes again is a fresh pull of everything.

## Decision

- **Files are bytes.** `LocalTree` lists paths with sizes, and reads and writes bytes. A pull decodes base64 content. A push sends UTF-8 content with `vfs.write_file` (which the host can three-way merge) and anything else with `vfs.write_binary_file` (which conflicts instead of merging, ADR-0079). A guest token therefore also needs `vfs.write_binary_file` to push binary files.
- **The baseline holds hashes, not content.** It maps each path under the synced prefix to the host's hash. The guest computes the same hash (SHA-256 in lowercase hex, `penumbra_vfs::blob_hash`) to tell whether a local file changed. Files are read, hashed and sent one at a time, so memory does not grow with the tree. A file the host returns must match the hash it reports, or the pull fails before anything is written.
- **Incremental sync.** `workspace::sync` lists the host and reads only files whose hash differs from the baseline. It removes files the host deleted. A file changed both locally and on the host is kept locally and its baseline is left alone, so the next push sends it with the old base hash and the host merges it or reports a conflict. `pull` is `sync` from an empty baseline. A push moves the baseline forward for every file the host accepted, so a second push sends nothing. `Baseline::encode` and `Baseline::decode` save it as versioned JSON, so a guest whose working copy outlives a boot can sync incrementally afterward.
- **Local refusals.** A push does not send a file over the VFS size limit (`MAX_FILE_BYTES`, 1 MiB) or outside the synced prefix (the baseline could not track it). Each is reported with its own code: `SYNC_RC_FILE_TOO_LARGE` or `SYNC_RC_OUTSIDE_PREFIX`. The guest sets these codes; the host never sends them.
- **The guest agent runs several tools per boot**, with a sync before each and a push after each. It also gains a `binary` tool that exercises the binary path in a real VM.
- **New dependencies of `penumbra_guest_abi`: `sha2` and `base64`.** Both are already in the workspace, are pure Rust, and build for the static guest.

Rejected alternatives:

- **Keep content in the baseline and compare strings.** This is simple, but memory grows with the tree.
- **Compare modification times instead of hashes.** This is cheaper, but times inside a VM say nothing about the host. A hash also catches a file that was rewritten with the same content.
- **Ask the host for changes since a revision.** This would need a new VFS tool and a changes log. Listing is one call, and hashes already identify what changed.

## Consequences

- Binary files and images reach the guest and come back as bytes. A text file keeps its line merge.
- A sync after a push, or after a small human edit, costs one listing plus one read per changed file.
- A push still reads and hashes every local file. A very large tree costs that much I/O on every push.
- The listing is one message, limited to 4 MiB by the wire format, so a tree with many tens of thousands of files under one prefix cannot be listed. Sync a narrower prefix until listing is paged.
- The baseline is in memory unless the guest saves it. The current guest boots from an initramfs and has no persistent working copy.
